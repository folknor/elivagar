//! Way geometry lookup for the relation tail. The writer appends compressed
//! coordinates and a flat table of ID-to-offset entries. After the offsets
//! are sorted by way ID, the reader maps both files and uses binary search
//! to find the coordinates to decode.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::node_index::LatLonE7;
use memmap2::Mmap;

const OFFSET_ENTRY_SIZE: usize = 16; // 8 bytes way_id + 8 bytes data_offset

struct WayEntry {
    way_id: WayId,
    data_offset: u64,
}
const _: () = assert!(std::mem::size_of::<WayEntry>() == OFFSET_ENTRY_SIZE);

/// An OSM way identifier, kept distinct from node and relation identifiers.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WayId(i64);

impl WayId {
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

/// 256 MB sort budget = 16M entries per chunk.
/// North America (210M ways) takes about 13 chunks. Denmark fits in 1 chunk.
const OFFSETS_SORT_BUDGET: usize = 256 * 1024 * 1024;
const ENTRIES_PER_CHUNK: usize = OFFSETS_SORT_BUDGET / OFFSET_ENTRY_SIZE;

// --- Varint helpers ---

#[allow(clippy::cast_possible_wrap)]
fn zigzag_encode(v: i32) -> u32 {
    ((v << 1) ^ (v >> 31)).cast_unsigned()
}

#[allow(clippy::cast_possible_wrap)]
fn zigzag_decode(v: u32) -> i32 {
    (v >> 1) as i32 ^ -((v & 1) as i32)
}

#[allow(clippy::cast_possible_truncation)]
fn write_varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn read_varint(data: &[u8], pos: &mut usize) -> io::Result<u64> {
    let mut result = 0;
    for shift in (0..=63).step_by(7) {
        let byte = *data
            .get(*pos)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated way varint"))?;
        *pos += 1;
        if shift == 63 && byte > 1 {
            break;
        }
        result |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Ok(result);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "way varint exceeds u64",
    ))
}

fn read_coord_varint(data: &[u8], pos: &mut usize) -> io::Result<u32> {
    u32::try_from(read_varint(data, pos)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "way varint exceeds u32"))
}

#[derive(Debug)]
pub(crate) struct IndexedWay {
    pub(crate) first_ref: i64,
    pub(crate) last_ref: i64,
    pub(crate) coords: Vec<LatLonE7>,
}

/// Encode absolute endpoint refs, coordinate count, first coordinate and deltas.
#[allow(clippy::cast_possible_truncation)]
fn encode_way(buf: &mut Vec<u8>, first_ref: i64, last_ref: i64, coords: &[LatLonE7]) {
    for node_ref in [first_ref, last_ref] {
        write_varint(buf, ((node_ref << 1) ^ (node_ref >> 63)).cast_unsigned());
    }
    write_varint(buf, coords.len() as u64);
    let LatLonE7 {
        lat: mut prev_lat,
        lon: mut prev_lon,
    } = coords[0];
    buf.extend_from_slice(&prev_lat.to_le_bytes());
    buf.extend_from_slice(&prev_lon.to_le_bytes());
    for coord in &coords[1..] {
        write_varint(
            buf,
            u64::from(zigzag_encode(coord.lat.wrapping_sub(prev_lat))),
        );
        write_varint(
            buf,
            u64::from(zigzag_encode(coord.lon.wrapping_sub(prev_lon))),
        );
        prev_lat = coord.lat;
        prev_lon = coord.lon;
    }
}

/// Decode a way's coordinates from the compressed data buffer at the given offset.
fn decode_way(data: &[u8], offset: usize) -> io::Result<IndexedWay> {
    let mut pos = offset;
    let mut read_ref = || {
        let value = read_varint(data, &mut pos)?;
        Ok::<_, io::Error>((value >> 1).cast_signed() ^ -(value & 1).cast_signed())
    };
    let first_ref = read_ref()?;
    let last_ref = read_ref()?;
    let count = usize::try_from(read_varint(data, &mut pos)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "way coordinate count overflow"))?;
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "way coordinate count is zero",
        ));
    }
    let min_payload = (count - 1)
        .checked_mul(2)
        .and_then(|deltas| deltas.checked_add(8))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "way coordinate count overflow")
        })?;
    if data.len().saturating_sub(pos) < min_payload {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated way coordinates",
        ));
    }
    let mut coords = Vec::with_capacity(count.min(1 << 20));

    let lat = i32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let lon = i32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
    pos += 8;
    coords.push(LatLonE7::new(lat, lon));

    let mut prev_lat = lat;
    let mut prev_lon = lon;
    for _ in 1..count {
        let dlat = zigzag_decode(read_coord_varint(data, &mut pos)?);
        let dlon = zigzag_decode(read_coord_varint(data, &mut pos)?);
        prev_lat = prev_lat.wrapping_add(dlat);
        prev_lon = prev_lon.wrapping_add(dlon);
        coords.push(LatLonE7::new(prev_lat, prev_lon));
    }
    Ok(IndexedWay {
        first_ref,
        last_ref,
        coords,
    })
}

// --- Offset entry I/O helpers ---

/// Read way_id from a sorted offsets mmap at entry index `idx`.
fn mmap_way_id(mmap: &[u8], idx: usize) -> WayId {
    let off = idx * OFFSET_ENTRY_SIZE;
    WayId::new(i64::from_le_bytes(
        mmap[off..off + 8]
            .try_into()
            .expect("offset mmap too short"),
    ))
}

/// Read data_offset from a sorted offsets mmap at entry index `idx`.
#[allow(clippy::cast_possible_truncation)]
fn mmap_data_offset(mmap: &[u8], idx: usize) -> usize {
    let off = idx * OFFSET_ENTRY_SIZE + 8;
    u64::from_le_bytes(
        mmap[off..off + 8]
            .try_into()
            .expect("offset mmap too short"),
    ) as usize
}

/// Binary search for `way_id` in a sorted offsets mmap with `count` entries.
fn mmap_binary_search(mmap: &[u8], count: usize, way_id: WayId) -> Option<usize> {
    let mut lo: usize = 0;
    let mut hi: usize = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match mmap_way_id(mmap, mid).cmp(&way_id) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Some(mid),
        }
    }
    None
}

/// Read `count` WayEntry records from a BufReader.
fn read_entries(reader: &mut BufReader<File>, count: usize) -> io::Result<Vec<WayEntry>> {
    let mut entries = Vec::with_capacity(count);
    let mut buf = [0u8; OFFSET_ENTRY_SIZE];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        let way_id = WayId::new(i64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]));
        let data_offset = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        entries.push(WayEntry {
            way_id,
            data_offset,
        });
    }
    Ok(entries)
}

/// Write WayEntry records as raw 16-byte LE pairs.
fn write_entries(writer: &mut BufWriter<File>, entries: &[WayEntry]) -> io::Result<()> {
    for e in entries {
        writer.write_all(&e.way_id.as_i64().to_le_bytes())?;
        writer.write_all(&e.data_offset.to_le_bytes())?;
    }
    writer.flush()?;
    Ok(())
}

// --- External sort for offset entries ---

fn duplicate_way_id(way_id: WayId) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("duplicate way ID {} in way index", way_id.as_i64()),
    )
}

/// Sequential reader for a sorted chunk of 16-byte offset entries.
struct OffsetChunkReader {
    reader: BufReader<File>,
    remaining: usize,
}

impl OffsetChunkReader {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        #[allow(clippy::cast_possible_truncation)]
        let len = file.metadata()?.len() as usize;
        let remaining = len / OFFSET_ENTRY_SIZE;
        Ok(OffsetChunkReader {
            reader: BufReader::with_capacity(1 << 20, file),
            remaining,
        })
    }

    fn read_entry(&mut self) -> io::Result<Option<(WayId, u64)>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let mut buf = [0u8; OFFSET_ENTRY_SIZE];
        self.reader.read_exact(&mut buf)?;
        self.remaining -= 1;
        let way_id = WayId::new(i64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]));
        let data_offset = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        Ok(Some((way_id, data_offset)))
    }
}

/// Merge heap entry - smallest way_id wins (reverse Ord for max-heap).
struct OffsetHeapEntry {
    way_id: WayId,
    data_offset: u64,
    chunk_idx: usize,
}

impl Eq for OffsetHeapEntry {}

impl PartialEq for OffsetHeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.way_id == other.way_id && self.chunk_idx == other.chunk_idx
    }
}

impl Ord for OffsetHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse: smallest way_id first from max-heap
        other
            .way_id
            .cmp(&self.way_id)
            .then_with(|| other.chunk_idx.cmp(&self.chunk_idx))
    }
}

impl PartialOrd for OffsetHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// K-way merge of sorted chunk files into a single sorted output.
fn merge_offset_chunks(chunk_paths: &[PathBuf], sorted_path: &Path) -> io::Result<()> {
    let mut readers: Vec<OffsetChunkReader> = Vec::with_capacity(chunk_paths.len());
    let mut heap = BinaryHeap::with_capacity(chunk_paths.len());

    for (idx, path) in chunk_paths.iter().enumerate() {
        let mut cr = OffsetChunkReader::open(path)?;
        if let Some((way_id, data_offset)) = cr.read_entry()? {
            heap.push(OffsetHeapEntry {
                way_id,
                data_offset,
                chunk_idx: idx,
            });
        }
        readers.push(cr);
    }

    let out_file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(sorted_path)?;
    let mut writer = BufWriter::with_capacity(1 << 20, out_file);

    let mut previous_id = None;
    while let Some(entry) = heap.pop() {
        if previous_id == Some(entry.way_id) {
            return Err(duplicate_way_id(entry.way_id));
        }
        previous_id = Some(entry.way_id);
        writer.write_all(&entry.way_id.as_i64().to_le_bytes())?;
        writer.write_all(&entry.data_offset.to_le_bytes())?;

        let idx = entry.chunk_idx;
        if let Some((way_id, data_offset)) = readers[idx].read_entry()? {
            heap.push(OffsetHeapEntry {
                way_id,
                data_offset,
                chunk_idx: idx,
            });
        }
    }

    writer.flush()?;
    Ok(())
}

/// External sort of the unsorted offsets file by way_id.
/// The phase12 drain appends offsets as parallel way tasks send their results,
/// so even Sort.Type_then_ID input can produce out-of-order offsets. Locations
/// mode can also deliver decoded blocks out of file order before dispatch.
/// Uses a 256 MB memory budget: reads chunks, sorts in RAM, writes temp files,
/// then k-way merges. Fast path for single-chunk datasets (no temp files).
fn sort_offsets_file(unsorted_path: &Path, sorted_path: &Path) -> io::Result<usize> {
    let file = File::open(unsorted_path)?;
    #[allow(clippy::cast_possible_truncation)]
    let file_len = file.metadata()?.len() as usize;
    let entry_count = file_len / OFFSET_ENTRY_SIZE;

    if entry_count == 0 {
        File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(sorted_path)?;
        return Ok(0);
    }

    let mut reader = BufReader::with_capacity(1 << 20, file);

    if entry_count <= ENTRIES_PER_CHUNK {
        // Fast path: everything fits in one chunk - sort in memory, write directly
        let mut entries = read_entries(&mut reader, entry_count)?;
        entries.sort_unstable_by_key(|e| e.way_id);
        for pair in entries.windows(2) {
            if pair[0].way_id == pair[1].way_id {
                return Err(duplicate_way_id(pair[0].way_id));
            }
        }
        let out_file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(sorted_path)?;
        let mut writer = BufWriter::with_capacity(1 << 20, out_file);
        write_entries(&mut writer, &entries)?;
        return Ok(entry_count);
    }

    // Multi-chunk external sort
    let dir = unsorted_path
        .parent()
        .expect("offsets file has no parent dir");
    let mut chunk_paths: Vec<PathBuf> = Vec::new();
    let mut remaining = entry_count;

    while remaining > 0 {
        let chunk_size = remaining.min(ENTRIES_PER_CHUNK);
        let mut entries = read_entries(&mut reader, chunk_size)?;
        entries.sort_unstable_by_key(|e| e.way_id);

        let chunk_path = dir.join(format!("way_offsets_chunk_{}.bin", chunk_paths.len()));
        let chunk_file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&chunk_path)?;
        let mut writer = BufWriter::with_capacity(1 << 20, chunk_file);
        write_entries(&mut writer, &entries)?;
        chunk_paths.push(chunk_path);
        remaining -= chunk_size;
    }
    // Drop reader to close unsorted file before merge
    drop(reader);

    let merged = merge_offset_chunks(&chunk_paths, sorted_path);

    // Cleanup temp chunk files
    for p in &chunk_paths {
        drop(std::fs::remove_file(p));
    }

    merged.map(|()| entry_count)
}

// --- WayIndex ---

pub struct WayIndexWriter {
    offsets_writer: BufWriter<File>,
    data_writer: BufWriter<File>,
    data_write_pos: u64,
    encode_buf: Vec<u8>,
    way_count: u64,
    offsets_path: PathBuf,
    data_path: PathBuf,
    sorted_offsets_path: PathBuf,
}

pub struct WayIndexReader {
    offsets_mmap: Option<Mmap>,
    data_mmap: Option<Mmap>,
    entry_count: usize,
    way_count: u64,
}

impl WayIndexWriter {
    /// Create a new writable way index. Creates two sequential temp files in `dir`:
    /// - `way_offsets.bin` - (way_id, data_offset) entries, 16 bytes each
    /// - `way_data.bin` - delta-varint compressed coordinates
    pub fn create(dir: &Path) -> io::Result<Self> {
        let offsets_path = dir.join("way_offsets.bin");
        let data_path = dir.join("way_data.bin");
        let sorted_offsets_path = dir.join("way_offsets_sorted.bin");

        let offsets_file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&offsets_path)?;

        let data_file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&data_path)?;

        Ok(WayIndexWriter {
            offsets_writer: BufWriter::with_capacity(65536, offsets_file),
            data_writer: BufWriter::with_capacity(65536, data_file),
            data_write_pos: 0,
            encode_buf: Vec::with_capacity(256),
            way_count: 0,
            offsets_path,
            data_path,
            sorted_offsets_path,
        })
    }

    /// Write geometry for a way. Delta-varint encodes coords and appends to data file,
    /// records (way_id, offset) in the offsets file.
    ///
    /// A failed put may leave a partial entry behind, so the writer must not
    /// be used again after an error.
    pub fn put(
        &mut self,
        way_id: WayId,
        first_ref: i64,
        last_ref: i64,
        coords: &[LatLonE7],
    ) -> io::Result<()> {
        if coords.is_empty() {
            return Ok(());
        }

        let data_offset = self.data_write_pos;

        // Encode compressed way into scratch buffer
        self.encode_buf.clear();
        encode_way(&mut self.encode_buf, first_ref, last_ref, coords);

        // Write compressed data
        self.data_writer.write_all(&self.encode_buf)?;
        self.data_write_pos += self.encode_buf.len() as u64;

        // Write offset entry: way_id (i64 LE) + data_offset (u64 LE) = 16 bytes
        self.offsets_writer
            .write_all(&way_id.as_i64().to_le_bytes())?;
        self.offsets_writer.write_all(&data_offset.to_le_bytes())?;

        self.way_count += 1;
        Ok(())
    }

    /// Call after all ways have been written. Sorts offset entries by way_id on disk
    /// via external merge sort, then mmaps both sorted offsets and compressed data,
    /// so a lookup is a binary search plus the decode of one way into a fresh
    /// coordinate vector. Returns InvalidData if an ID has more than one offset
    /// entry.
    ///
    /// Replacing the serial drain and this sort with per-worker segments, or
    /// with geometry published to relations as ways land, was weighed and
    /// not built. On the Norway locations bench of 2026-11-29 the drain
    /// worked on its own thread (2.5 s, with 70 ms of send waits in the way
    /// tasks), and this sort and the populate fell inside a 0.1 to 0.2 s
    /// pool dip at the barrier before a tail running at full pool width.
    /// Norway takes the single-chunk sort (up to 16M ways); the multi-chunk
    /// merge a planet run takes has not been timed on its own, and is the
    /// place to look if that barrier ever shows idle at planet.
    pub fn finish_writing(mut self) -> io::Result<WayIndexReader> {
        self.offsets_writer.flush()?;
        self.data_writer.flush()?;
        drop(self.offsets_writer);
        drop(self.data_writer);
        // Release encode scratch buffer
        self.encode_buf = Vec::new();

        if self.way_count == 0 {
            return Ok(WayIndexReader {
                offsets_mmap: None,
                data_mmap: None,
                entry_count: 0,
                way_count: 0,
            });
        }

        // Sort offsets by way ID.
        let entry_count = sort_offsets_file(&self.offsets_path, &self.sorted_offsets_path)?;

        // Remove unsorted offsets - no longer needed
        drop(std::fs::remove_file(&self.offsets_path));

        // Mmap sorted offsets (read-only) for binary search
        let offsets_file = File::open(&self.sorted_offsets_path)?;
        // SAFETY: file is written and flushed by sort_offsets_file above,
        // no other process modifies it.
        let offsets_mmap = Some(unsafe { Mmap::map(&offsets_file)? });

        // Mmap compressed data (read-only) for decode
        let data_file = File::open(&self.data_path)?;
        // SAFETY: file is written and flushed above, no other process modifies it.
        let data_mmap = Some(unsafe { Mmap::map(&data_file)? });

        // Warm both maps before the relation tail reads them. The tail looks
        // ways up in relation order, which the append order of way_data.bin
        // does not follow, so a cold index costs one synchronous small read
        // per page touched; the main pass's own sort-chunk writes can evict
        // the index while it is still being appended. At planet on bygg
        // (2026-11-16) that was 1.4M major faults across the tail. One
        // sequential populate per map reads it back at readahead size.
        let start = std::time::Instant::now();
        let mut fell_back = 0;
        for map in [&offsets_mmap, &data_mmap].into_iter().flatten() {
            fell_back += populate(map)?;
        }
        crate::telemetry::BusyCounter::WAY_INDEX_POPULATE
            .emit(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
        crate::telemetry::emit_counter_usize("way_index_populate_willneed", fell_back);

        let data_bytes = data_mmap.as_ref().map_or(0, |m| m.len());
        let index_bytes = entry_count * OFFSET_ENTRY_SIZE;
        crate::telemetry::emit_counter_u64("way_index_ways", self.way_count);
        crate::telemetry::emit_counter_usize("way_index_data_bytes", data_bytes);
        crate::telemetry::emit_counter_usize("way_index_index_bytes", index_bytes);
        let data_mb = data_bytes as f64 / (1024.0 * 1024.0);
        let index_mb = index_bytes as f64 / (1024.0 * 1024.0);
        eprintln!(
            "  Way index: {} ways, {data_mb:.1} MB compressed data, {index_mb:.1} MB index (mmap'd)",
            self.way_count
        );

        Ok(WayIndexReader {
            offsets_mmap,
            data_mmap,
            entry_count,
            way_count: self.way_count,
        })
    }
}

/// Prefault a read-only file map with `MADV_POPULATE_READ`. A kernel that
/// does not know the advice (before Linux 5.14: `EINVAL`) gets the weaker
/// `WILLNEED` prefetch request instead, and the return value counts that
/// fallback (1) so the run records which warmup it got. Any other failure
/// is an I/O error on the index itself and is returned.
fn populate(map: &Mmap) -> io::Result<usize> {
    #[cfg(target_os = "linux")]
    {
        match map.advise(memmap2::Advice::PopulateRead) {
            Ok(()) => return Ok(0),
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
            Err(e) => return Err(e),
        }
    }
    map.advise(memmap2::Advice::WillNeed)?;
    Ok(1)
}

impl WayIndexReader {
    /// Look up geometry for a way by ID. Only valid after `finish_writing()`.
    /// Returns decoded coordinates, None if way_id was never stored, or an
    /// error if the indexed data is corrupt.
    pub fn get(&self, way_id: WayId) -> io::Result<Option<IndexedWay>> {
        if self.way_count == 0 {
            return Ok(None);
        }
        let offsets = self.offsets_mmap.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "finished way index has no offsets map",
            )
        })?;
        let Some(idx) = mmap_binary_search(offsets, self.entry_count, way_id) else {
            return Ok(None);
        };
        let data_offset = mmap_data_offset(offsets, idx);
        let data = self.data_mmap.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "finished way index has no data map",
            )
        })?;
        decode_way(data, data_offset).map(Some)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn create_and_get_empty() {
        let dir = crate::SCRATCH.dir(module_path!(), "create_and_get_empty");
        let idx = WayIndexWriter::create(dir.as_path())
            .unwrap()
            .finish_writing()
            .unwrap();
        assert!(idx.get(WayId::new(1)).unwrap().is_none());
    }

    #[test]
    fn put_and_get() {
        let dir = crate::SCRATCH.dir(module_path!(), "put_and_get");
        let mut idx = WayIndexWriter::create(dir.as_path()).unwrap();
        let coords = [
            LatLonE7::new(10, 20),
            LatLonE7::new(30, 40),
            LatLonE7::new(50, 60),
        ];
        idx.put(WayId::new(100), 0, 0, &coords).unwrap();
        let idx = idx.finish_writing().unwrap();
        let result = idx.get(WayId::new(100)).unwrap().unwrap().coords;
        assert_eq!(result, coords);
    }

    #[test]
    fn put_multiple_ways() {
        let dir = crate::SCRATCH.dir(module_path!(), "put_multiple_ways");
        let mut idx = WayIndexWriter::create(dir.as_path()).unwrap();

        let coords_a = [LatLonE7::new(1, 2)];
        let coords_b = [LatLonE7::new(10, 20), LatLonE7::new(30, 40)];
        let coords_c = [
            LatLonE7::new(100, 200),
            LatLonE7::new(300, 400),
            LatLonE7::new(500, 600),
            LatLonE7::new(700, 800),
        ];

        idx.put(WayId::new(5), 0, 0, &coords_a).unwrap();
        idx.put(WayId::new(42), 0, 0, &coords_b).unwrap();
        idx.put(WayId::new(999), 0, 0, &coords_c).unwrap();
        let idx = idx.finish_writing().unwrap();

        assert_eq!(idx.get(WayId::new(5)).unwrap().unwrap().coords, coords_a);
        assert_eq!(idx.get(WayId::new(42)).unwrap().unwrap().coords, coords_b);
        assert_eq!(idx.get(WayId::new(999)).unwrap().unwrap().coords, coords_c);
    }

    #[test]
    fn finish_produces_readable_index() {
        let dir = crate::SCRATCH.dir(module_path!(), "finish_produces_readable_index");
        let mut idx = WayIndexWriter::create(dir.as_path()).unwrap();
        idx.put(
            WayId::new(7),
            0,
            0,
            &[LatLonE7::new(1, 2), LatLonE7::new(3, 4)],
        )
        .unwrap();
        let idx = idx.finish_writing().unwrap();
        assert_eq!(
            idx.get(WayId::new(7)).unwrap().unwrap().coords,
            [LatLonE7::new(1, 2), LatLonE7::new(3, 4)]
        );
    }

    #[test]
    fn get_nonexistent() {
        let dir = crate::SCRATCH.dir(module_path!(), "get_nonexistent");
        let mut idx = WayIndexWriter::create(dir.as_path()).unwrap();
        idx.put(WayId::new(1), 0, 0, &[LatLonE7::new(1, 2)])
            .unwrap();
        let idx = idx.finish_writing().unwrap();
        // way_id 9999 was never written.
        assert!(idx.get(WayId::new(9999)).unwrap().is_none());
    }

    #[test]
    fn empty_way() {
        // put() with empty coords is a no-op - no entry written.
        let dir = crate::SCRATCH.dir(module_path!(), "empty_way");
        let mut idx = WayIndexWriter::create(dir.as_path()).unwrap();
        let empty: [LatLonE7; 0] = [];
        idx.put(WayId::new(50), 0, 0, &empty).unwrap();
        let idx = idx.finish_writing().unwrap();
        assert!(idx.get(WayId::new(50)).unwrap().is_none());
    }

    #[test]
    fn roundtrip_delta_heavy() {
        let dir = crate::SCRATCH.dir(module_path!(), "roundtrip_delta_heavy");
        let mut idx = WayIndexWriter::create(dir.as_path()).unwrap();
        let coords = [
            LatLonE7::new(550_000_000, 120_000_000),
            LatLonE7::new(550_000_001, 120_000_000), // tiny delta
            LatLonE7::new(550_000_001, 120_000_000), // zero delta
            LatLonE7::new(-200_000_000, -400_000_000), // large negative jump
            LatLonE7::new(0, 0),                     // jump to origin
        ];
        idx.put(WayId::new(1), 0, 0, &coords).unwrap();
        let idx = idx.finish_writing().unwrap();
        assert_eq!(idx.get(WayId::new(1)).unwrap().unwrap().coords, coords);
    }

    #[test]
    fn way_delta_varint_roundtrips_full_i32_range() {
        let mut coords = vec![
            LatLonE7::new(0, -1_799_000_000),
            LatLonE7::new(0, 1_799_000_000),
            LatLonE7::new(i32::MAX, i32::MIN),
            LatLonE7::new(i32::MIN, i32::MAX),
            LatLonE7::new(i32::MIN, i32::MIN),
            LatLonE7::new(i32::MAX, i32::MAX),
        ];

        // Generate deterministic values across the full bit range without a test dependency.
        let mut state = 0x9E37_79B9_u32;
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let lat = i32::from_le_bytes(state.to_le_bytes());

            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let lon = i32::from_le_bytes(state.to_le_bytes());
            coords.push(LatLonE7::new(lat, lon));
        }

        let mut encoded = Vec::new();
        encode_way(&mut encoded, i64::MIN, i64::MAX, &coords);
        assert_eq!(decode_way(&encoded, 0).unwrap().coords, coords);
    }

    #[test]
    fn way_index_round_trips_endpoint_refs() {
        let dir = crate::SCRATCH.dir(module_path!(), "way_index_round_trips_endpoint_refs");
        let mut writer = WayIndexWriter::create(dir.as_path()).unwrap();
        let id = WayId::new(17);
        let coords = [LatLonE7::new(1, 2), LatLonE7::new(3, 4)];
        writer.put(id, i64::MIN, i64::MAX, &coords).unwrap();
        let way = writer.finish_writing().unwrap().get(id).unwrap().unwrap();
        assert_eq!((way.first_ref, way.last_ref), (i64::MIN, i64::MAX));
        assert_eq!(way.coords, coords);
    }

    #[test]
    fn zigzag_roundtrip() {
        for v in [0, 1, -1, 127, -128, i32::MAX, i32::MIN] {
            assert_eq!(zigzag_decode(zigzag_encode(v)), v);
        }
    }

    #[test]
    fn unsorted_way_ids() {
        // Ways may arrive out of order from parallel processing.
        // finish_writing sorts them for binary search.
        let dir = crate::SCRATCH.dir(module_path!(), "unsorted_way_ids");
        let mut idx = WayIndexWriter::create(dir.as_path()).unwrap();
        idx.put(WayId::new(500), 0, 0, &[LatLonE7::new(50, 60)])
            .unwrap();
        idx.put(WayId::new(100), 0, 0, &[LatLonE7::new(10, 20)])
            .unwrap();
        idx.put(WayId::new(300), 0, 0, &[LatLonE7::new(30, 40)])
            .unwrap();
        let idx = idx.finish_writing().unwrap();

        assert_eq!(
            idx.get(WayId::new(100)).unwrap().unwrap().coords,
            [LatLonE7::new(10, 20)]
        );
        assert_eq!(
            idx.get(WayId::new(300)).unwrap().unwrap().coords,
            [LatLonE7::new(30, 40)]
        );
        assert_eq!(
            idx.get(WayId::new(500)).unwrap().unwrap().coords,
            [LatLonE7::new(50, 60)]
        );
        assert!(idx.get(WayId::new(200)).unwrap().is_none());
    }

    #[test]
    fn finish_rejects_duplicate_way_ids() {
        let dir = crate::SCRATCH.dir(module_path!(), "finish_rejects_duplicate_way_ids");
        let mut idx = WayIndexWriter::create(dir.as_path()).expect("create way index");
        for (id, coord) in [(42, 10), (1, 20), (42, 30)] {
            idx.put(WayId::new(id), 0, 0, &[LatLonE7::new(coord, coord)])
                .expect("append way geometry");
        }

        let Err(error) = idx.finish_writing() else {
            panic!("finalized way index with a duplicate ID");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "duplicate way ID 42 in way index");
    }

    #[test]
    fn merge_rejects_duplicate_way_ids_across_chunks() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "merge_rejects_duplicate_way_ids_across_chunks",
        );
        let chunk_paths = [
            dir.as_path().join("first.bin"),
            dir.as_path().join("second.bin"),
        ];
        for (path, ids) in chunk_paths.iter().zip([[1, 7], [3, 7]]) {
            let entries = ids.map(|id| WayEntry {
                way_id: WayId::new(id),
                data_offset: 0,
            });
            let file = File::create(path).expect("create sorted chunk");
            write_entries(&mut BufWriter::new(file), &entries).expect("write sorted chunk");
        }

        let error = merge_offset_chunks(&chunk_paths, &dir.as_path().join("sorted.bin"))
            .expect_err("merge must reject duplicate IDs across chunks");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "duplicate way ID 7 in way index");
    }
}
