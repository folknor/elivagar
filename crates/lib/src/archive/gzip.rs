//! The one gzip encoder: tile payloads, directories and metadata all go
//! through [`gzip_compress`].
//!
//! It produces exactly the bytes `flate2::write::GzEncoder::new(Vec::new(),
//! Compression::new(level))` followed by `write_all` and `finish` produces,
//! while keeping one raw-DEFLATE `Compress` per level per thread instead of
//! building a fresh context per call.
//!
//! Byte identity is a property of the drive sequence, not just the level.
//! The DEFLATE bitstream depends on how the stream is fed: at level 0 the
//! stored-block split follows the output space offered per call, and at
//! level 1 a `None` call opens a non-final block that a first-call `Finish`
//! would not. So this mirrors `GzEncoder`'s writer exactly: `None` calls
//! into an empty 32 KiB window until all input is consumed, then `Finish`
//! calls into the same window until `StreamEnd`. Another drive (one
//! `Finish` call into a bound-sized buffer, `Compress::new_gzip`'s zlib
//! wrapper with its own OS byte) can change archive bytes.
//!
//! The cached state is fixed size per level (window, hash chains, pending
//! buffer), so unlike pooled assembly scratch it cannot grow toward the
//! fattest tile a thread has seen; the footprint is one context per level
//! each thread has used. The output `Vec` stays fresh per call and owned by
//! the caller, growing as a plain `Vec` does, as it did under `GzEncoder`.

use std::cell::RefCell;
use std::io;

use flate2::{Compress, Compression, Crc, FlushCompress, Status};

/// `GzEncoder`'s internal writer buffer, which bounds the output space of
/// every codec call. Part of the byte-identity contract.
const WINDOW_BYTES: usize = 32 * 1024;
/// gzip levels 0 through 9.
const LEVELS: usize = 10;

struct Context {
    compress: Compress,
    window: Box<[u8]>,
}

impl Context {
    fn new(level: u32) -> Self {
        Self {
            compress: Compress::new(Compression::new(level), false),
            window: vec![0; WINDOW_BYTES].into_boxed_slice(),
        }
    }
}

thread_local! {
    static CONTEXTS: RefCell<[Option<Box<Context>>; LEVELS]> =
        const { RefCell::new([const { None }; LEVELS]) };
}

/// Gzip `data` at `level` (0-9), byte-identical to flate2's `GzEncoder`.
pub(crate) fn gzip_compress(data: &[u8], level: u32) -> io::Result<Vec<u8>> {
    let slot = usize::try_from(level)
        .ok()
        .filter(|&slot| slot < LEVELS)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("gzip level {level} is outside 0-9"),
            )
        })?;
    // Take the context out of its slot so no borrow is held while
    // compressing, and so a context abandoned by an error or unwind is
    // dropped rather than returned: `Compress::reset` does not clear every
    // piece of mid-stream state (an open level-1 block survives it).
    let cached = CONTEXTS.with(|contexts| contexts.borrow_mut()[slot].take());
    let mut context = cached.unwrap_or_else(|| Box::new(Context::new(level)));
    let out = drive(&mut context, data, level)?;
    context.compress.reset();
    CONTEXTS.with(|contexts| contexts.borrow_mut()[slot] = Some(context));
    Ok(out)
}

fn drive(context: &mut Context, data: &[u8], level: u32) -> io::Result<Vec<u8>> {
    let Context { compress, window } = context;
    let mut out = header(level).to_vec();

    let mut input = data;
    while !input.is_empty() {
        let before_in = compress.total_in();
        let before_out = compress.total_out();
        compress
            .compress(input, window, FlushCompress::None)
            .map_err(io::Error::other)?;
        let consumed = delta(compress.total_in(), before_in)?;
        let produced = delta(compress.total_out(), before_out)?;
        out.extend_from_slice(&window[..produced]);
        if consumed == 0 && produced == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "gzip encoder made no progress",
            ));
        }
        input = &input[consumed..];
    }

    loop {
        let before_out = compress.total_out();
        let status = compress
            .compress(&[], window, FlushCompress::Finish)
            .map_err(io::Error::other)?;
        let produced = delta(compress.total_out(), before_out)?;
        out.extend_from_slice(&window[..produced]);
        if status == Status::StreamEnd {
            break;
        }
        if produced == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "gzip encoder stalled before stream end",
            ));
        }
    }

    let mut crc = Crc::new();
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    out.extend_from_slice(&crc.amount().to_le_bytes());
    Ok(out)
}

fn delta(after: u64, before: u64) -> io::Result<usize> {
    usize::try_from(after - before).map_err(io::Error::other)
}

/// `GzBuilder::new()`'s header: no optional fields, mtime 0, XFL from the
/// level, OS 255 (flate2's reproducible "unknown").
fn header(level: u32) -> [u8; 10] {
    let xfl = if level >= 9 {
        2
    } else if level <= 1 {
        4
    } else {
        0
    };
    [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 255]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;

    fn reference(data: &[u8], level: u32) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Compression::new(level));
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    /// Deterministic bytes that compress somewhat: a xorshift stream folded
    /// into a small alphabet, so matches exist but are not trivial.
    fn sample(len: usize, alphabet: u8) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                #[allow(clippy::cast_possible_truncation)]
                let byte = (state >> 32) as u8;
                byte % alphabet
            })
            .collect()
    }

    #[test]
    fn matches_gz_encoder_at_every_level_and_boundary() {
        let lens = [
            0, 1, 261, 262, 263, 4095, 32_762, 32_763, 32_768, 32_769, 65_535, 65_536, 65_541,
            200_000,
        ];
        for level in 0..=9 {
            for &len in &lens {
                for alphabet in [4, 255] {
                    let data = sample(len, alphabet);
                    assert_eq!(
                        gzip_compress(&data, level).unwrap(),
                        reference(&data, level),
                        "level {level} len {len} alphabet {alphabet}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_reused_context_matches_a_fresh_one() {
        let big = sample(300_000, 255);
        let small = sample(5_000, 8);
        for level in [1, 3, 6, 9] {
            gzip_compress(&big, level).unwrap();
            assert_eq!(
                gzip_compress(&small, level).unwrap(),
                reference(&small, level)
            );
            assert_eq!(
                gzip_compress(&small, level).unwrap(),
                reference(&small, level)
            );
        }
    }

    #[test]
    fn rejects_levels_above_nine() {
        assert!(gzip_compress(b"x", 10).is_err());
    }
}
