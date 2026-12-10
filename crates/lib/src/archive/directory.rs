//! PMTiles v3 directories: the columnar varint codec and the run types the
//! reader hands out.
//!
//! On the wire a directory entry with run length zero is a pointer to a leaf
//! directory. The decoder yields full-width `DirEntry`s, every field a `u64`
//! as the spec's unbounded varints are, so the reader accepts any run or
//! payload length a conforming archive carries. The writer encodes from its
//! own narrower `WireEntry`, 24 bytes, since it holds entries in bulk and
//! never emits a run or payload past `u32`. Archive consumers see
//! [`TileRun`]s whose run lengths are nonzero by type, and [`TileRuns`] for
//! run lookup.

use crate::{DecodeError, DecodeErrorKind};
use std::io;
use std::num::NonZeroU64;

use protohoggr::{Cursor, encode_varint};

use crate::tiling::{ARCHIVE_ID_END, TileId};

/// A reference to one stored tile payload, relative to the tile data section
/// of the archive it came from. Multiple runs may point at the same blob. A
/// blob reference from one archive means nothing in another; bounds checks
/// cannot detect that mix-up, so callers must not make it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct BlobRef {
    pub offset: u64,
    pub length: u64,
}

/// One run of consecutive tile ids sharing one payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TileRun {
    start: TileId,
    run_length: NonZeroU64,
    blob: BlobRef,
}

impl TileRun {
    /// A run whose ids all lie below the first z32 id, or `None`.
    pub fn new(start: TileId, run_length: NonZeroU64, blob: BlobRef) -> Option<Self> {
        let end = start.raw().checked_add(run_length.get())?;
        (end <= ARCHIVE_ID_END).then_some(Self {
            start,
            run_length,
            blob,
        })
    }

    pub fn start(&self) -> TileId {
        self.start
    }

    /// Exclusive end id. A raw `u64`: the end of the last run may be the
    /// first id past z31, which is not an address.
    pub fn end(&self) -> u64 {
        self.start.raw() + self.run_length.get()
    }

    pub fn run_length(&self) -> NonZeroU64 {
        self.run_length
    }

    pub fn blob(&self) -> BlobRef {
        self.blob
    }

    pub fn contains(&self, tile_id: u64) -> bool {
        self.start.raw() <= tile_id && tile_id < self.end()
    }
}

/// Every tile run of one archive, sorted by start id and non-overlapping.
/// Only the reader constructs it, after validating the directory tree, so
/// lookups here can rely on those invariants.
#[derive(Clone, Debug, Default)]
pub struct TileRuns {
    runs: Vec<TileRun>,
}

impl TileRuns {
    /// Sort and check non-overlap. Ends are already bounded by `TileRun`.
    pub(crate) fn from_unsorted(mut runs: Vec<TileRun>) -> Result<Self, DecodeError> {
        runs.sort_unstable_by_key(|run| run.start.raw());
        let mut prev_end = 0_u64;
        for run in &runs {
            if run.start.raw() < prev_end {
                return Err(DecodeError::new(
                    DecodeErrorKind::Malformed,
                    "directory",
                    "PMTiles tile runs overlap",
                ));
            }
            prev_end = run.end();
        }
        Ok(Self { runs })
    }

    pub fn as_slice(&self) -> &[TileRun] {
        &self.runs
    }

    pub fn len(&self) -> usize {
        self.runs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// The run covering `tile_id`, if any.
    pub fn covering(&self, tile_id: TileId) -> Option<&TileRun> {
        let index = self.runs.partition_point(|run| run.start <= tile_id);
        self.runs
            .get(index.checked_sub(1)?)
            .filter(|run| run.contains(tile_id.raw()))
    }

    /// The payload addressed by `tile_id`, if any.
    pub fn find(&self, tile_id: TileId) -> Option<BlobRef> {
        self.covering(tile_id).map(TileRun::blob)
    }

    /// Runs intersecting the id range `[start, end)`. A returned run may
    /// begin before `start` or end after `end`; callers clip.
    pub fn intersecting(&self, start: u64, end: u64) -> &[TileRun] {
        if start >= end {
            return &[];
        }
        let first = self.runs.partition_point(|run| run.end() <= start);
        let last = self.runs.partition_point(|run| run.start.raw() < end);
        &self.runs[first..last]
    }
}

/// One directory entry as the writer holds and encodes it: run length zero
/// is a leaf pointer. Narrow by design (see the module doc).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WireEntry {
    pub(crate) tile_id: u64,
    pub(crate) offset: u64,
    pub(crate) length: u32,
    pub(crate) run_length: u32,
}

/// One directory entry as decoded, at the spec's full width: run length
/// zero is a leaf pointer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirEntry {
    pub(crate) tile_id: u64,
    pub(crate) offset: u64,
    pub(crate) length: u64,
    pub(crate) run_length: u64,
}

impl From<WireEntry> for DirEntry {
    fn from(entry: WireEntry) -> Self {
        Self {
            tile_id: entry.tile_id,
            offset: entry.offset,
            length: u64::from(entry.length),
            run_length: u64::from(entry.run_length),
        }
    }
}

impl TryFrom<DirEntry> for WireEntry {
    type Error = io::Error;

    /// The writer's re-read of a directory it encoded itself; a field past
    /// `u32` there is a broken writer invariant, not an input property.
    fn try_from(entry: DirEntry) -> io::Result<Self> {
        let narrow = |value: u64, name: &str| {
            u32::try_from(value).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("writer directory {name} exceeds u32"),
                )
            })
        };
        Ok(Self {
            tile_id: entry.tile_id,
            offset: entry.offset,
            length: narrow(entry.length, "length")?,
            run_length: narrow(entry.run_length, "run length")?,
        })
    }
}

/// Encode directory entries in PMTiles v3 columnar varint format.
///
/// Columns are tile ID deltas, run lengths, lengths, then offsets. Offset
/// zero means contiguous with the previous payload; other values store
/// `offset + 1` so the first entry can represent offset zero.
#[hotpath::measure]
pub(crate) fn encode_directory(entries: &[WireEntry]) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();

    let count = u64::try_from(entries.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many directory entries"))?;
    encode_varint(&mut buf, count);

    let mut prev_tile_id = 0_u64;
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 && entry.tile_id <= prev_tile_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory tile IDs must be strictly increasing",
            ));
        }
        encode_varint(&mut buf, entry.tile_id - prev_tile_id);
        prev_tile_id = entry.tile_id;
    }

    for entry in entries {
        encode_varint(&mut buf, u64::from(entry.run_length));
    }

    for entry in entries {
        encode_varint(&mut buf, u64::from(entry.length));
    }

    // Zero is reserved for contiguity, so an explicit offset stores offset+1.
    for (index, entry) in entries.iter().enumerate() {
        let contiguous = index > 0 && {
            let previous = &entries[index - 1];
            previous.offset.checked_add(u64::from(previous.length)) == Some(entry.offset)
        };
        if contiguous {
            encode_varint(&mut buf, 0);
        } else {
            let encoded_offset = entry.offset.checked_add(1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "directory offset cannot be represented",
                )
            })?;
            encode_varint(&mut buf, encoded_offset);
        }
    }

    Ok(buf)
}

/// Decode a PMTiles v3 directory from its columnar varint encoding.
///
/// An empty directory (count zero) is accepted although the spec asks for at
/// least one entry: the writer emits one for an archive with no tiles, and
/// refusing it would make those archives unreadable. Zero-length payloads are
/// accepted for the same reason; zero-length leaf pointers are refused by the
/// reader's traversal, where the entry's role is known. Bytes left after the
/// offset column are refused: the data must be exactly one directory.
pub(crate) fn decode_directory(data: &[u8]) -> Result<Vec<DirEntry>, DecodeError> {
    let invalid =
        |message: String| DecodeError::new(DecodeErrorKind::Malformed, "directory", message);
    let mut c = Cursor::new(data);

    let count = c
        .read_varint()
        .map_err(|e| DecodeError::caused("directory count", e))?;
    let count = usize::try_from(count)
        .map_err(|_| invalid("directory count does not fit address space".to_string()))?;
    // Each entry needs four varints of at least one byte each, after the
    // count varint. Run lengths address many tiles without adding entries.
    if count > c.remaining() / 4 {
        return Err(invalid(
            "directory entry count exceeds encoded data length".to_string(),
        ));
    }

    let mut tile_ids = Vec::with_capacity(count);
    let mut prev: u64 = 0;
    for _ in 0..count {
        let delta = c
            .read_varint()
            .map_err(|e| DecodeError::caused("directory tile_id delta", e))?;
        if !tile_ids.is_empty() && delta == 0 {
            return Err(invalid(
                "tile_id delta must be positive after first entry".to_string(),
            ));
        }
        prev = prev
            .checked_add(delta)
            .ok_or_else(|| invalid("tile_id delta: cumulative overflow".to_string()))?;
        // Every entry, leaf pointers included, names a tile address.
        if TileId::new(prev).is_none() {
            return Err(invalid(
                "tile_id delta: id lies beyond the last addressable PMTiles tile".to_string(),
            ));
        }
        tile_ids.push(prev);
    }

    let mut read_column = |name: &str| -> Result<Vec<u64>, DecodeError> {
        let mut column = Vec::with_capacity(count);
        for _ in 0..count {
            column.push(
                c.read_varint()
                    .map_err(|e| DecodeError::caused(format!("directory {name}"), e))?,
            );
        }
        Ok(column)
    };
    let run_lengths = read_column("run_length")?;
    let lengths = read_column("length")?;

    let mut entries: Vec<DirEntry> = Vec::with_capacity(count);
    for i in 0..count {
        let v = c
            .read_varint()
            .map_err(|e| DecodeError::caused("directory offset", e))?;
        let offset = if v == 0 {
            let Some(prev_entry) = i.checked_sub(1).map(|p| entries[p]) else {
                return Err(invalid(
                    "offset: zero sentinel is invalid for first entry".to_string(),
                ));
            };
            prev_entry
                .offset
                .checked_add(prev_entry.length)
                .ok_or_else(|| invalid("offset: contiguous addition overflow".to_string()))?
        } else {
            v - 1
        };
        entries.push(DirEntry {
            tile_id: tile_ids[i],
            offset,
            length: lengths[i],
            run_length: run_lengths[i],
        });
    }
    if c.remaining() != 0 {
        return Err(invalid(format!(
            "{} bytes follow the directory's last column",
            c.remaining()
        )));
    }

    Ok(entries)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn directory_uses_column_order_and_offset_sentinels() {
        let entries = [
            WireEntry {
                tile_id: 5,
                offset: 0,
                length: 100,
                run_length: 3,
            },
            WireEntry {
                tile_id: 10,
                offset: 100,
                length: 50,
                run_length: 1,
            },
            WireEntry {
                tile_id: 17,
                offset: 500,
                length: 25,
                run_length: 0,
            },
        ];
        let bytes = [
            3, // Entry count
            5, 5, 7, // Tile ID deltas
            3, 1, 0, // Run lengths (zero marks a leaf pointer)
            100, 50, 25, // Payload lengths
            1, 0, 0xF5, 0x03, // Offset zero, contiguous offset, and explicit offset 500
        ];

        assert_eq!(
            encode_directory(&entries)
                .expect("encode directory")
                .as_slice(),
            &bytes[..]
        );
        assert_eq!(
            decode_directory(&bytes).expect("decode directory"),
            entries.map(DirEntry::from)
        );
    }

    #[test]
    fn directory_roundtrip_preserves_generated_entries() {
        let mut state = 0xD1B5_4A32_D192_ED03_u64;

        for case in 0_usize..128 {
            let count = case % 48;
            let mut entries: Vec<WireEntry> = Vec::with_capacity(count);
            let mut tile_id = 0_u64;
            let mut offset;

            for index in 0..count {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                if index == 0 {
                    tile_id = state % 5;
                    offset = state % 100;
                } else {
                    tile_id += state % 11 + 1;
                    let previous = entries.last().expect("previous entry exists");
                    let end = previous.offset + u64::from(previous.length);
                    offset = if state & 1 == 0 {
                        end
                    } else {
                        end + (state % 53) + 1
                    };
                }

                let value = u32::try_from(state >> 32).expect("shifted random value fits u32");
                let length = value;
                let run_length = if state & 4 == 0 { 0 } else { value };
                entries.push(WireEntry {
                    tile_id,
                    offset,
                    length,
                    run_length,
                });
            }

            let encoded = encode_directory(&entries).expect("encode generated directory");
            let decoded = decode_directory(&encoded).expect("decode generated directory");
            let entries: Vec<DirEntry> = entries.into_iter().map(DirEntry::from).collect();
            assert_eq!(
                decoded, entries,
                "directory roundtrip failed in case {case}"
            );
        }
    }

    fn encode_directory_raw(
        tile_deltas: &[u64],
        run_lengths: &[u64],
        lengths: &[u64],
        offsets: &[u64],
    ) -> Vec<u8> {
        assert_eq!(tile_deltas.len(), run_lengths.len());
        assert_eq!(tile_deltas.len(), lengths.len());
        assert_eq!(tile_deltas.len(), offsets.len());
        let mut out = Vec::new();
        encode_varint(&mut out, tile_deltas.len() as u64);
        for column in [tile_deltas, run_lengths, lengths, offsets] {
            for &v in column {
                encode_varint(&mut out, v);
            }
        }
        out
    }

    #[test]
    fn decode_directory_rejects_truncated_stream() {
        // count=1 and one tile_id delta, but missing remaining columns.
        let mut raw = Vec::new();
        encode_varint(&mut raw, 1);
        encode_varint(&mut raw, 5);
        let err = decode_directory(&raw).expect_err("should fail on truncated directory");
        assert_eq!(err.kind(), DecodeErrorKind::Malformed);
    }

    #[test]
    fn decode_directory_rejects_trailing_bytes() {
        let mut raw = encode_directory_raw(&[5], &[1], &[10], &[1]);
        assert!(decode_directory(&raw).is_ok());
        raw.push(0);
        let err = decode_directory(&raw).expect_err("trailing byte must fail");
        assert!(err.to_string().contains("follow"));
    }

    #[test]
    fn decode_directory_keeps_lengths_past_u32() {
        let wide = u64::from(u32::MAX) + 7;
        let raw = encode_directory_raw(&[5], &[wide], &[wide], &[1]);
        let entries = decode_directory(&raw).expect("wide lengths are spec-valid");
        assert_eq!((entries[0].run_length, entries[0].length), (wide, wide));
        assert!(WireEntry::try_from(entries[0]).is_err());
    }

    #[test]
    fn decode_directory_rejects_zero_offset_for_first_entry() {
        let raw = encode_directory_raw(&[5], &[1], &[10], &[0]);
        let err = decode_directory(&raw).expect_err("first entry offset sentinel must fail");
        assert!(err.to_string().contains("invalid for first entry"));
    }

    #[test]
    fn decode_directory_rejects_contiguous_offset_overflow() {
        // Entry 0: explicit offset v=u64::MAX => offset=u64::MAX-1, length=10.
        // Entry 1: contiguous sentinel (v=0) => (u64::MAX-1)+10 overflows.
        let raw = encode_directory_raw(&[5, 1], &[1, 1], &[10, 1], &[u64::MAX, 0]);
        let err = decode_directory(&raw).expect_err("contiguous offset overflow should fail");
        assert!(err.to_string().contains("overflow"));
    }

    #[test]
    fn decode_directory_rejects_tile_id_delta_overflow() {
        let raw = encode_directory_raw(&[5, u64::MAX], &[1, 1], &[1, 1], &[1, 2]);
        let err = decode_directory(&raw).expect_err("tile_id overflow should fail");
        assert!(err.to_string().contains("cumulative overflow"));
    }

    #[test]
    fn decode_directory_rejects_ids_beyond_the_address_space() {
        let last = ARCHIVE_ID_END - 1;
        let raw = encode_directory_raw(&[last], &[1], &[1], &[1]);
        assert!(
            decode_directory(&raw).is_ok(),
            "the last z31 id is addressable"
        );
        // A leaf pointer (run length 0) is checked like any other entry.
        let raw = encode_directory_raw(&[last + 1], &[0], &[1], &[1]);
        let err = decode_directory(&raw).expect_err("an id past z31 must fail");
        assert!(err.to_string().contains("beyond"));
    }

    fn run(start: u64, len: u64, offset: u64) -> TileRun {
        TileRun::new(
            TileId::new(start).expect("test value"),
            NonZeroU64::new(len).expect("test value"),
            BlobRef { offset, length: 7 },
        )
        .expect("test value")
    }

    #[test]
    fn tile_runs_reject_overlap_and_ends_past_z31() {
        assert!(TileRuns::from_unsorted(vec![run(12, 1, 200), run(10, 3, 100)]).is_err());
        assert!(TileRuns::from_unsorted(vec![run(13, 1, 200), run(10, 3, 100)]).is_ok());
        let last = TileId::new(ARCHIVE_ID_END - 1).expect("test value");
        let blob = BlobRef {
            offset: 0,
            length: 1,
        };
        assert!(TileRun::new(last, NonZeroU64::new(1).expect("test value"), blob).is_some());
        assert!(TileRun::new(last, NonZeroU64::new(2).expect("test value"), blob).is_none());
    }

    #[test]
    fn lookups_cover_run_interiors_boundaries_and_misses() {
        let runs =
            TileRuns::from_unsorted(vec![run(10, 3, 100), run(20, 2, 200)]).expect("test value");
        let at = |id| {
            runs.find(TileId::new(id).expect("test value"))
                .map(|blob| blob.offset)
        };
        assert_eq!((at(10), at(11), at(12)), (Some(100), Some(100), Some(100)));
        assert_eq!(at(20), Some(200));
        assert_eq!((at(9), at(13), at(22)), (None, None, None));
        assert_eq!(runs.intersecting(11, 21).len(), 2);
        assert_eq!(runs.intersecting(13, 20).len(), 0);
        assert_eq!(runs.intersecting(0, 11).len(), 1);
        assert!(runs.intersecting(11, 11).is_empty());
        assert!(runs.intersecting(12, 11).is_empty());
    }
}
