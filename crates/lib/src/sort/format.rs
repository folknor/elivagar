//! Sort chunk file layout.
//!
//! Every chunk file, single-partition or multi, has one layout:
//!
//! ```text
//! magic [8]
//! section count u32
//! section table, one 48-byte entry per section in partition order:
//!   partition u32, records u32, record bytes u64 (sum of 12 + payload len),
//!   data offset u64, data end u64, directory offset u64,
//!   directory entries u32, reserved u32
//! section data, back to back
//! section directories, back to back, one 32-byte entry per populated bucket:
//!   bucket u32, records u32, record bytes u64, offset u64,
//!   skip records u32, skip bytes u32
//! ```
//!
//! A record is `u64 key, u32 payload len, payload`. A bucket is one of the
//! (at most 4096) equal tile-id slices of the partition that
//! [`BucketGeometry`] defines; the hot-partition splitter cuts pieces only at
//! bucket edges, so every source of a partition shares the same seek points.
//!
//! Plain section data is the records themselves, and a directory entry's
//! offset is the exact byte of its bucket's first record. Compressed section
//! data is a run of independent frames, each preceded by an inline header
//! (`compressed len u64, record bytes u64, records u32`). A frame closes at
//! the first bucket edge once it holds `FRAME_TARGET_BYTES`, so a directory
//! entry names its frame's header offset plus the records and bytes of the
//! earlier buckets in that frame: entering a piece replays less than one
//! target of decoded bytes, never a section prefix.
//!
//! Readers of a whole section ignore the directory and validate the stream:
//! frame headers, frame termination (an LZ4 frame's EndMark is the last four
//! bytes of its extent; a Snappy frame's extent ends on a chunk boundary)
//! and section totals. Decoder rejections are corruption. Piece readers
//! validate every directory entry they are routed by: each owned bucket's
//! tile interval, record count and byte count, the replayed prefix, and each
//! frame header against the directory's frame grouping.

use std::collections::VecDeque;

use super::*;

pub(super) const MAGIC_LEN: u64 = 8;
const SECTION_TABLE_START: u64 = MAGIC_LEN + 4;
const SECTION_ENTRY_LEN: usize = 48;
const DIRECTORY_ENTRY_LEN: usize = 32;
const FRAME_HEADER_LEN: usize = 20;

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four-byte field"))
}

fn le_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight-byte field"))
}
const RECORD_HEADER_LEN: u64 = 12;
/// A compressed frame closes at the first bucket edge at or past this many
/// decoded record bytes.
pub(super) const FRAME_TARGET_BYTES: u64 = 256 * 1024;
const READ_BUFFER_BYTES: usize = 256 * 1024;
/// Buckets per partition: the granularity of hot-partition piece cuts.
pub(crate) const MAX_BUCKETS: u64 = 4096;

fn chunk_magic(compression: ChunkCompression, order: u8) -> [u8; 8] {
    // Byte 4 names the key layout: `K` is the 40-bit tile, 8-bit layer,
    // 16-bit rank packing of `SortKey`. Byte 5 names the file layout: `B` is
    // the sectioned layout with bucket directories and framed compressed
    // sections. Chunks of the older key layout (`S`) or the older unindexed
    // file layouts (`R` multi, `W` whole) read as corrupt rather than
    // misparsed.
    let mut magic = *b"ELVGKBT1";
    magic[6] = match compression {
        ChunkCompression::None => b'T',
        ChunkCompression::Lz4 => b'L',
        ChunkCompression::Snappy => b'S',
    };
    magic[7] = b'1'.checked_add(order).expect("sort order tag fits magic");
    magic
}

fn check_magic(
    file: &mut File,
    path: &Path,
    compression: ChunkCompression,
    order: u8,
) -> Result<(), ChunkStoreError> {
    let mut actual = [0; 8];
    file.read_exact(&mut actual)
        .map_err(ChunkStoreError::read)?;
    let expected = chunk_magic(compression, order);
    if actual == expected {
        return Ok(());
    }
    let kind = if actual[..6] != expected[..6] {
        ChunkStoreErrorKind::Corrupt
    } else if actual[6] != expected[6] {
        ChunkStoreErrorKind::CompressionMismatch
    } else {
        ChunkStoreErrorKind::OrderMismatch
    };
    Err(ChunkStoreError::new(
        kind,
        format!(
            "sort chunk {} has header {:?}; expected {:?} for {compression:?} compression (--compress-sort-chunks) and order tag {order}",
            path.display(),
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(&expected),
        ),
    ))
}

fn corrupt(message: impl Into<String>) -> ChunkStoreError {
    ChunkStoreError::new(ChunkStoreErrorKind::Corrupt, message)
}

// ---------------------------------------------------------------------------
// Bucket geometry
// ---------------------------------------------------------------------------

/// The fixed tile-id buckets of one partition, shared by the chunk writer's
/// directories and the assemble piece planner.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BucketGeometry {
    pub(crate) start: u64,
    pub(crate) end: u64,
    shift: u32,
    pub(crate) count: usize,
}

impl BucketGeometry {
    pub(crate) fn of(partition: usize) -> Self {
        let (start, end) = partition_tile_range(partition);
        let width = end - start;
        let mut shift = 0u32;
        while (width >> shift) > MAX_BUCKETS {
            shift += 1;
        }
        let count = usize::try_from((width + (1 << shift) - 1) >> shift)
            .expect("at most MAX_BUCKETS buckets");
        Self {
            start,
            end,
            shift,
            count,
        }
    }

    /// The bucket of a tile already checked to lie in the partition.
    fn bucket(self, tile: u64) -> usize {
        usize::try_from((tile - self.start) >> self.shift).expect("bucket index fits usize")
    }

    /// The half-open tile interval of a bucket.
    pub(crate) fn tiles(self, bucket: usize) -> (u64, u64) {
        let start = self.start + ((bucket as u64) << self.shift);
        (start, self.end.min(start + (1 << self.shift)))
    }
}

// ---------------------------------------------------------------------------
// Chunk compression selection
// ---------------------------------------------------------------------------

/// Compression algorithm for sort chunk files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkCompression {
    /// No compression (default). Fastest writes, largest files.
    #[default]
    None,
    /// LZ4 frame compression (lz4_flex). Good ratio, pure Rust.
    Lz4,
    /// Snappy frame compression (snap crate). Lower per-call overhead.
    Snappy,
}

/// Maximum additional serialization memory per active compressed chunk write.
pub(super) const COMPRESSED_CHUNK_BUFFER_SIZE: usize = 1 << 20;

/// Coalesces the small record fields into bounded writes before they reach a
/// frame encoder. Large payloads pass through directly after the pending bytes
/// are flushed, so memory does not grow with the chunk size.
pub(super) struct ChunkSerializationBuffer<'a> {
    writer: &'a mut dyn Write,
    buffer: Vec<u8>,
}

impl<'a> ChunkSerializationBuffer<'a> {
    fn with_buffer(writer: &'a mut dyn Write, mut buffer: Vec<u8>) -> Self {
        buffer.clear();
        Self { writer, buffer }
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            self.writer.write_all(&self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }

    fn into_buffer(mut self) -> io::Result<Vec<u8>> {
        self.flush_buffer()?;
        Ok(self.buffer)
    }
}

impl Write for ChunkSerializationBuffer<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        if bytes.len() >= COMPRESSED_CHUNK_BUFFER_SIZE {
            self.flush_buffer()?;
            self.writer.write_all(bytes)?;
            return Ok(bytes.len());
        }
        if self.buffer.len() + bytes.len() > COMPRESSED_CHUNK_BUFFER_SIZE {
            self.flush_buffer()?;
        }
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()?;
        self.writer.flush()
    }
}

/// The LZ4 frame settings of every chunk frame: independent blocks, no
/// checksums, no content size, block size chosen by the encoder from its
/// first write. [`LZ4_FRAME_PREFIXES`] is the reader's copy of what this
/// emits, and a test holds the two together.
fn lz4_frame_info() -> lz4_flex::frame::FrameInfo {
    lz4_flex::frame::FrameInfo::new()
        .content_checksum(false)
        .block_checksums(false)
}

/// Magic, descriptor flags, block-size byte and header checksum of each
/// frame [`lz4_frame_info`] can produce (the encoder's automatic block size
/// picks 64 KiB, 256 KiB or 4 MiB; 1 MiB is the remaining standard size),
/// with that block size. The reader accepts these and no other descriptor,
/// so the block loop below them can rely on independent, checksum-free
/// blocks.
const LZ4_FRAME_PREFIXES: [([u8; 7], usize); 4] = [
    ([0x04, 0x22, 0x4D, 0x18, 0x60, 0x40, 0x82], 64 << 10),
    ([0x04, 0x22, 0x4D, 0x18, 0x60, 0x50, 0xFB], 256 << 10),
    ([0x04, 0x22, 0x4D, 0x18, 0x60, 0x60, 0x51], 1 << 20),
    ([0x04, 0x22, 0x4D, 0x18, 0x60, 0x70, 0x73], 4 << 20),
];
/// A block size with this bit set stores its bytes uncompressed.
const LZ4_UNCOMPRESSED_BLOCK: u32 = 0x8000_0000;

pub(super) fn write_compressed_frame<W: Write>(
    writer: &mut W,
    compression: ChunkCompression,
    scratch: &mut Vec<u8>,
    serialize: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    match compression {
        ChunkCompression::None => unreachable!(),
        ChunkCompression::Lz4 => {
            let mut encoder = FrameEncoder::with_frame_info(lz4_frame_info(), writer);
            let mut buffered =
                ChunkSerializationBuffer::with_buffer(&mut encoder, std::mem::take(scratch));
            serialize(&mut buffered)?;
            *scratch = buffered.into_buffer()?;
            encoder.finish().map_err(io::Error::other)?;
        }
        ChunkCompression::Snappy => {
            let mut encoder = snap::write::FrameEncoder::new(writer);
            let mut buffered =
                ChunkSerializationBuffer::with_buffer(&mut encoder, std::mem::take(scratch));
            serialize(&mut buffered)?;
            *scratch = buffered.into_buffer()?;
            encoder.flush()?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Chunk file names
// ---------------------------------------------------------------------------

pub(super) fn chunk_path(tmp_dir: &Path, chunk_no: usize, partition: usize) -> PathBuf {
    tmp_dir.join(format!(
        "chunk_{chunk_no:04}_z{PARTITION_SPLIT_Z}p{partition:05}.bin"
    ))
}

pub(super) fn multi_chunk_path(tmp_dir: &Path, chunk_no: usize) -> PathBuf {
    tmp_dir.join(format!("chunk_{chunk_no:04}_z{PARTITION_SPLIT_Z}m.bin"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChunkFileKind {
    Partition(usize),
    Multi,
}

pub(super) fn parse_chunk_filename(
    path: &Path,
) -> Result<Option<(usize, ChunkFileKind)>, ChunkStoreError> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    if !name.starts_with("chunk_") || !name.ends_with(".bin") {
        return Ok(None);
    }
    let invalid = || {
        ChunkStoreError::new(
            ChunkStoreErrorKind::Stale,
            format!(
                "unsupported sort chunk name {name}; regenerate chunks with split zoom {PARTITION_SPLIT_Z}"
            ),
        )
    };
    let body = &name[6..name.len() - 4];
    let (id, suffix) = body.split_once("_z").ok_or_else(invalid)?;
    let chunk_no = id.parse().map_err(|_| invalid())?;
    if let Some(zoom) = suffix.strip_suffix('m') {
        if zoom.parse::<u8>().map_err(|_| invalid())? != PARTITION_SPLIT_Z {
            return Err(invalid());
        }
        return Ok(Some((chunk_no, ChunkFileKind::Multi)));
    }
    let (zoom, partition) = suffix.split_once('p').ok_or_else(invalid)?;
    let partition: usize = partition.parse().map_err(|_| invalid())?;
    if zoom.parse::<u8>().map_err(|_| invalid())? != PARTITION_SPLIT_Z
        || partition >= SORT_PARTITIONS
    {
        return Err(invalid());
    }
    Ok(Some((chunk_no, ChunkFileKind::Partition(partition))))
}

pub(super) type ChunkScanEntry = (usize, ChunkFileKind, PathBuf);
pub(super) type ChunkById = Vec<Option<(ChunkFileKind, PathBuf)>>;

pub(super) fn scan_chunk_files(tmp_dir: &Path) -> Result<Vec<ChunkScanEntry>, ChunkStoreError> {
    let mut out = Vec::new();
    match fs::read_dir(tmp_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                if let Some((chunk_no, kind)) = parse_chunk_filename(&path)? {
                    out.push((chunk_no, kind, path));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    out.sort_unstable_by_key(|(chunk_no, _, _)| *chunk_no);
    Ok(out)
}

pub(super) fn chunk_files_by_id(tmp_dir: &Path) -> Result<ChunkById, ChunkStoreError> {
    let scanned = scan_chunk_files(tmp_dir)?;
    let max_id = scanned
        .iter()
        .map(|(chunk_no, _, _)| *chunk_no)
        .max()
        .map_or(0, |id| id + 1);
    let mut by_id = vec![None; max_id];
    for (chunk_no, kind, path) in scanned {
        if by_id[chunk_no].is_some() {
            return Err(ChunkStoreError::new(
                ChunkStoreErrorKind::Stale,
                format!("duplicate chunk id {chunk_no} in {}", tmp_dir.display()),
            ));
        }
        by_id[chunk_no] = Some((kind, path));
    }
    Ok(by_id)
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

pub(super) fn write_chunk_records_presorted(
    records: &[SortRecord],
    path: &Path,
    compression: ChunkCompression,
    order: u8,
) -> io::Result<()> {
    write_records(records, path, compression, order)
}

#[derive(Clone, Copy)]
pub(super) struct PartitionRange {
    partition: usize,
    start: usize,
    end: usize,
}

pub(super) fn partition_ranges_by_key(
    len: usize,
    mut key_at: impl FnMut(usize) -> SortKey,
) -> Vec<PartitionRange> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < len {
        let partition = key_at(start).partition();
        let next_key = partition_next_key(partition);
        let mut end = start + 1;
        while end < len && key_at(end) < next_key {
            end += 1;
        }
        ranges.push(PartitionRange {
            partition,
            start,
            end,
        });
        start = end;
    }
    ranges
}

/// The staging owns payloads either per record or in a shared arena. Both
/// sources serialize through the same layout and compression path.
pub(super) trait RecordSource {
    fn len(&self) -> usize;
    fn record(&self, index: usize) -> (SortKey, &[u8]);
}

impl RecordSource for [SortRecord] {
    fn len(&self) -> usize {
        self.len()
    }
    fn record(&self, index: usize) -> (SortKey, &[u8]) {
        (self[index].key, &self[index].data)
    }
}

pub(super) struct PayloadSource<'a>(&'a [PayloadRef], &'a [u8]);
impl RecordSource for PayloadSource<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn record(&self, index: usize) -> (SortKey, &[u8]) {
        let record = self.0[index];
        (record.key, record.bytes(self.1))
    }
}

fn chunk_u32(value: impl TryInto<u32>, field: &str) -> io::Result<u32> {
    value.try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("sort chunk {field} exceeds u32"),
        )
    })
}

/// Tracks the logical file position itself, so no section or frame boundary
/// asks the `BufWriter` for its position and forces it to flush.
struct CountingWriter<W: Write> {
    inner: BufWriter<W>,
    position: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.position += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SectionEntry {
    pub(super) partition: usize,
    pub(super) records: u32,
    /// Decoded record bytes, `12 + payload len` summed, for either codec.
    pub(super) raw_bytes: u64,
    data_offset: u64,
    data_end: u64,
    directory_offset: u64,
    directory_count: u32,
}

impl SectionEntry {
    fn encode(&self) -> io::Result<[u8; SECTION_ENTRY_LEN]> {
        let mut out = [0u8; SECTION_ENTRY_LEN];
        out[0..4].copy_from_slice(&chunk_u32(self.partition, "partition id")?.to_le_bytes());
        out[4..8].copy_from_slice(&self.records.to_le_bytes());
        out[8..16].copy_from_slice(&self.raw_bytes.to_le_bytes());
        out[16..24].copy_from_slice(&self.data_offset.to_le_bytes());
        out[24..32].copy_from_slice(&self.data_end.to_le_bytes());
        out[32..40].copy_from_slice(&self.directory_offset.to_le_bytes());
        out[40..44].copy_from_slice(&self.directory_count.to_le_bytes());
        Ok(out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryEntry {
    bucket: usize,
    records: u32,
    raw_bytes: u64,
    /// Plain: the bucket's first record. Compressed: its frame's header.
    offset: u64,
    /// Records and bytes of earlier buckets in the same frame.
    skip_records: u32,
    skip_bytes: u32,
}

impl DirectoryEntry {
    fn encode(&self) -> io::Result<[u8; DIRECTORY_ENTRY_LEN]> {
        let mut out = [0u8; DIRECTORY_ENTRY_LEN];
        out[0..4].copy_from_slice(&chunk_u32(self.bucket, "bucket index")?.to_le_bytes());
        out[4..8].copy_from_slice(&self.records.to_le_bytes());
        out[8..16].copy_from_slice(&self.raw_bytes.to_le_bytes());
        out[16..24].copy_from_slice(&self.offset.to_le_bytes());
        out[24..28].copy_from_slice(&self.skip_records.to_le_bytes());
        out[28..32].copy_from_slice(&self.skip_bytes.to_le_bytes());
        Ok(out)
    }

    fn decode(bytes: &[u8; DIRECTORY_ENTRY_LEN]) -> Self {
        Self {
            bucket: le_u32(bytes, 0) as usize,
            records: le_u32(bytes, 4),
            raw_bytes: le_u64(bytes, 8),
            offset: le_u64(bytes, 16),
            skip_records: le_u32(bytes, 24),
            skip_bytes: le_u32(bytes, 28),
        }
    }
}

struct BucketRun {
    bucket: usize,
    start: usize,
    end: usize,
    raw_bytes: u64,
}

fn bucket_runs<S: RecordSource + ?Sized>(
    source: &S,
    range: PartitionRange,
    geometry: BucketGeometry,
) -> Vec<BucketRun> {
    let mut runs: Vec<BucketRun> = Vec::new();
    for index in range.start..range.end {
        let (key, data) = source.record(index);
        let bucket = geometry.bucket(key.tile().raw());
        let bytes = RECORD_HEADER_LEN + data.len() as u64;
        match runs.last_mut() {
            Some(run) if run.bucket == bucket => {
                run.end = index + 1;
                run.raw_bytes += bytes;
            }
            _ => runs.push(BucketRun {
                bucket,
                start: index,
                end: index + 1,
                raw_bytes: bytes,
            }),
        }
    }
    runs
}

pub(super) fn write_records<S: RecordSource + ?Sized>(
    source: &S,
    path: &Path,
    compression: ChunkCompression,
    order: u8,
) -> io::Result<()> {
    write_records_into(source, || File::create(path), compression, order)
}

/// `write_records` over whatever `open` returns, opened only after the
/// records validate. The chunk ends with an explicit flush whose error is
/// the write's result: dropping a `BufWriter` flushes too, but swallows the
/// error, and a chunk whose section table never reached the disk would then
/// be published. Tests open a writer that fails there.
#[allow(clippy::too_many_lines)]
fn write_records_into<S: RecordSource + ?Sized, W: Write + Seek>(
    source: &S,
    open: impl FnOnce() -> io::Result<W>,
    compression: ChunkCompression,
    order: u8,
) -> io::Result<()> {
    let _wait = wait_span(&WAIT.sort_chunk_write);
    chunk_u32(source.len(), "record count")?;
    for index in 0..source.len() {
        let tile = source.record(index).0.tile();
        if !tile.is_profile() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("sort chunk key for tile {tile} lies beyond the profile"),
            ));
        }
    }
    let serialize = |out: &mut dyn Write, start: usize, end: usize| -> io::Result<()> {
        for index in start..end {
            let (key, data) = source.record(index);
            let len = chunk_u32(data.len(), "payload length")?;
            out.write_all(&key.raw().to_le_bytes())?;
            out.write_all(&len.to_le_bytes())?;
            out.write_all(data)?;
        }
        Ok(())
    };
    let ranges = partition_ranges_by_key(source.len(), |index| source.record(index).0);
    let section_count = chunk_u32(ranges.len(), "section count")?;
    let mut out = CountingWriter {
        inner: BufWriter::with_capacity(1 << 20, open()?),
        position: 0,
    };
    let mut scratch = Vec::with_capacity(if compression == ChunkCompression::None {
        0
    } else {
        COMPRESSED_CHUNK_BUFFER_SIZE
    });
    out.write_all(&chunk_magic(compression, order))?;
    out.write_all(&section_count.to_le_bytes())?;
    out.write_all(&vec![0u8; ranges.len() * SECTION_ENTRY_LEN])?;

    let mut sections = Vec::with_capacity(ranges.len());
    let mut directories = Vec::with_capacity(ranges.len());
    for &range in &ranges {
        let runs = bucket_runs(source, range, BucketGeometry::of(range.partition));
        let data_offset = out.position;
        let mut entries = Vec::with_capacity(runs.len());
        if compression == ChunkCompression::None {
            for run in &runs {
                entries.push(DirectoryEntry {
                    bucket: run.bucket,
                    records: chunk_u32(run.end - run.start, "bucket record count")?,
                    raw_bytes: run.raw_bytes,
                    offset: out.position,
                    skip_records: 0,
                    skip_bytes: 0,
                });
                serialize(&mut out, run.start, run.end)?;
            }
        } else {
            let mut first = 0;
            while first < runs.len() {
                // Take buckets until the frame reaches the target, so every
                // bucket's in-frame prefix stays below it.
                let mut last = first;
                let mut frame_raw = 0u64;
                loop {
                    frame_raw += runs[last].raw_bytes;
                    last += 1;
                    if last == runs.len() || frame_raw >= FRAME_TARGET_BYTES {
                        break;
                    }
                }
                let header_at = out.position;
                let (mut skip_records, mut skip_bytes) = (0u32, 0u64);
                for run in &runs[first..last] {
                    let records = chunk_u32(run.end - run.start, "bucket record count")?;
                    entries.push(DirectoryEntry {
                        bucket: run.bucket,
                        records,
                        raw_bytes: run.raw_bytes,
                        offset: header_at,
                        skip_records,
                        skip_bytes: chunk_u32(skip_bytes, "frame prefix bytes")?,
                    });
                    skip_records += records;
                    skip_bytes += run.raw_bytes;
                }
                out.write_all(&[0u8; FRAME_HEADER_LEN])?;
                let frame_start = out.position;
                write_compressed_frame(&mut out, compression, &mut scratch, |frame| {
                    serialize(frame, runs[first].start, runs[last - 1].end)
                })?;
                let frame_end = out.position;
                // The frame's length is known only after encoding it. One
                // patch per frame of at least the target size.
                let mut header = [0u8; FRAME_HEADER_LEN];
                header[0..8].copy_from_slice(&(frame_end - frame_start).to_le_bytes());
                header[8..16].copy_from_slice(&frame_raw.to_le_bytes());
                header[16..20].copy_from_slice(&skip_records.to_le_bytes());
                out.inner.seek(SeekFrom::Start(header_at))?;
                out.inner.write_all(&header)?;
                out.inner.seek(SeekFrom::Start(frame_end))?;
                first = last;
            }
        }
        sections.push(SectionEntry {
            partition: range.partition,
            records: chunk_u32(range.end - range.start, "section record count")?,
            raw_bytes: runs.iter().map(|run| run.raw_bytes).sum(),
            data_offset,
            data_end: out.position,
            directory_offset: 0,
            directory_count: chunk_u32(entries.len(), "directory entry count")?,
        });
        directories.push(entries);
    }
    for (section, entries) in sections.iter_mut().zip(&directories) {
        section.directory_offset = out.position;
        for entry in entries {
            out.write_all(&entry.encode()?)?;
        }
    }
    out.inner.seek(SeekFrom::Start(SECTION_TABLE_START))?;
    for section in &sections {
        out.inner.write_all(&section.encode()?)?;
    }
    out.inner.flush()
}

pub(super) fn write_partitioned_records<S: RecordSource + ?Sized>(
    source: &S,
    tmp_dir: &Path,
    chunk_no: usize,
    compression: ChunkCompression,
    order: u8,
) -> io::Result<PathBuf> {
    let ranges = partition_ranges_by_key(source.len(), |index| source.record(index).0);
    let path = if ranges.len() == 1 {
        chunk_path(tmp_dir, chunk_no, ranges[0].partition)
    } else {
        multi_chunk_path(tmp_dir, chunk_no)
    };
    write_records(source, &path, compression, order)?;
    Ok(path)
}

pub(super) fn write_partitioned_sort_chunk(
    records: &[SortRecord],
    tmp_dir: &Path,
    chunk_no: usize,
    compression: ChunkCompression,
    order: u8,
) -> io::Result<PathBuf> {
    write_partitioned_records(records, tmp_dir, chunk_no, compression, order)
}

pub(super) fn write_partitioned_payload_chunk(
    records: &[PayloadRef],
    payload: &[u8],
    tmp_dir: &Path,
    chunk_no: usize,
    compression: ChunkCompression,
    order: u8,
) -> io::Result<PathBuf> {
    write_partitioned_records(
        &PayloadSource(records, payload),
        tmp_dir,
        chunk_no,
        compression,
        order,
    )
}

/// `write_partitioned_payload_chunk` for presorted records on `lanes` lanes.
/// Plain chunks write the data region positionally from every lane and are
/// byte-identical to the serial writer's; compressed chunks keep the serial
/// streaming writer, whose frame sizes are only known once encoded.
pub(super) fn write_partitioned_payload_chunk_lanes(
    records: &[PayloadRef],
    payload: &[u8],
    tmp_dir: &Path,
    chunk_no: usize,
    compression: ChunkCompression,
    order: u8,
    lanes: usize,
) -> io::Result<PathBuf> {
    let source = PayloadSource(records, payload);
    if lanes <= 1 || compression != ChunkCompression::None {
        return write_partitioned_records(&source, tmp_dir, chunk_no, compression, order);
    }
    let ranges = partition_ranges_by_key(records.len(), |index| records[index].key);
    let path = if ranges.len() == 1 {
        chunk_path(tmp_dir, chunk_no, ranges[0].partition)
    } else {
        multi_chunk_path(tmp_dir, chunk_no)
    };
    write_plain_records_lanes(&source, &ranges, &path, order, lanes)?;
    Ok(path)
}

/// The plain layout of `write_records`, planned up front: plain section data
/// is the records back to back in input order, so every offset follows from
/// record sizes alone. The file is sized exactly, each lane writes one
/// contiguous span of the data region, and the caller writes the header,
/// section table and directories once every lane has reached its span end.
fn write_plain_records_lanes(
    source: &PayloadSource<'_>,
    ranges: &[PartitionRange],
    path: &Path,
    order: u8,
    lanes: usize,
) -> io::Result<()> {
    let _wait = wait_span(&WAIT.sort_chunk_write);
    chunk_u32(source.len(), "record count")?;
    for index in 0..source.len() {
        let (key, data) = source.record(index);
        let tile = key.tile();
        if !tile.is_profile() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("sort chunk key for tile {tile} lies beyond the profile"),
            ));
        }
        chunk_u32(data.len(), "payload length")?;
    }
    let section_count = chunk_u32(ranges.len(), "section count")?;
    let data_start = SECTION_TABLE_START + (ranges.len() * SECTION_ENTRY_LEN) as u64;
    let mut position = data_start;
    let mut sections = Vec::with_capacity(ranges.len());
    let mut directories = Vec::with_capacity(ranges.len());
    for &range in ranges {
        let runs = bucket_runs(source, range, BucketGeometry::of(range.partition));
        let data_offset = position;
        let mut entries = Vec::with_capacity(runs.len());
        for run in &runs {
            entries.push(DirectoryEntry {
                bucket: run.bucket,
                records: chunk_u32(run.end - run.start, "bucket record count")?,
                raw_bytes: run.raw_bytes,
                offset: position,
                skip_records: 0,
                skip_bytes: 0,
            });
            position += run.raw_bytes;
        }
        sections.push(SectionEntry {
            partition: range.partition,
            records: chunk_u32(range.end - range.start, "section record count")?,
            raw_bytes: runs.iter().map(|run| run.raw_bytes).sum(),
            data_offset,
            data_end: position,
            directory_offset: 0,
            directory_count: chunk_u32(entries.len(), "directory entry count")?,
        });
        directories.push(entries);
    }
    let data_end = position;
    let mut tail = Vec::new();
    for (section, entries) in sections.iter_mut().zip(&directories) {
        section.directory_offset = position;
        for entry in entries {
            tail.extend_from_slice(&entry.encode()?);
            position += DIRECTORY_ENTRY_LEN as u64;
        }
    }
    let mut head = Vec::with_capacity(16 + sections.len() * SECTION_ENTRY_LEN);
    head.extend_from_slice(&chunk_magic(ChunkCompression::None, order));
    head.extend_from_slice(&section_count.to_le_bytes());
    for section in &sections {
        head.extend_from_slice(&section.encode()?);
    }

    let file = File::create(path)?;
    file.set_len(position)?;
    write_data_lanes(&file, source, data_start, data_end, lanes)?;
    file.write_all_at(&head, 0)?;
    file.write_all_at(&tail, data_end)
}

/// Positional writes shared by every lane of one chunk. The chunk file is
/// the only production target; tests use a target that fails a helper's
/// write, to prove its error survives the join.
trait PositionalWrite: Sync {
    fn write_all_at(&self, bytes: &[u8], at: u64) -> io::Result<()>;
}

impl PositionalWrite for File {
    fn write_all_at(&self, bytes: &[u8], at: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(self, bytes, at)
    }
}

/// Write the data region `data_start..data_end` from `lanes` lanes, each a
/// contiguous span of records of about equal bytes, and check that every
/// lane ended exactly where the plan put its span's end. A lane stages at
/// most `LANE_BUFFER` bytes; a record that would not fit is preceded by a
/// flush, and a payload larger than the buffer is written straight from the
/// arena.
fn write_data_lanes(
    file: &impl PositionalWrite,
    source: &PayloadSource<'_>,
    data_start: u64,
    data_end: u64,
    lanes: usize,
) -> io::Result<()> {
    const LANE_BUFFER: usize = 1 << 20;

    let total = data_end - data_start;
    let mut spans = Vec::with_capacity(lanes);
    let (mut start, mut start_at, mut written) = (0usize, data_start, 0u64);
    for index in 0..source.len() {
        written += RECORD_HEADER_LEN + source.record(index).1.len() as u64;
        let lane = spans.len() as u64 + 1;
        if lane < lanes as u64 && written * lanes as u64 >= total * lane {
            spans.push((start, index + 1, start_at, data_start + written));
            start = index + 1;
            start_at = data_start + written;
        }
    }
    spans.push((start, source.len(), start_at, data_end));

    super::lanes::run_lanes(spans.len(), |lane| {
        let (first, end, mut at, span_end) = spans[lane];
        let mut buf = Vec::with_capacity(LANE_BUFFER);
        for index in first..end {
            let (key, data) = source.record(index);
            // `RECORD_HEADER_LEN`: the u64 key and the u32 length.
            let record_len = size_of::<u64>() + size_of::<u32>() + data.len();
            if buf.len() + record_len > LANE_BUFFER && !buf.is_empty() {
                file.write_all_at(&buf, at)?;
                at += buf.len() as u64;
                buf.clear();
            }
            buf.extend_from_slice(&key.raw().to_le_bytes());
            buf.extend_from_slice(&chunk_u32(data.len(), "payload length")?.to_le_bytes());
            if record_len > LANE_BUFFER {
                file.write_all_at(&buf, at)?;
                at += buf.len() as u64;
                buf.clear();
                file.write_all_at(data, at)?;
                at += data.len() as u64;
            } else {
                buf.extend_from_slice(data);
            }
        }
        file.write_all_at(&buf, at)?;
        at += buf.len() as u64;
        if at == span_end {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "sort chunk lane ended at byte {at}, planned {span_end}"
            )))
        }
    })
    .into_iter()
    .collect::<io::Result<()>>()
}

pub(super) fn write_payload_chunk_records_presorted(
    records: &[PayloadRef],
    payload: &[u8],
    path: &Path,
    compression: ChunkCompression,
    order: u8,
) -> io::Result<()> {
    write_records(&PayloadSource(records, payload), path, compression, order)
}

// ---------------------------------------------------------------------------
// Section table
// ---------------------------------------------------------------------------

/// One chunk file, opened once when its section table is read and shared by
/// every directory and merge reader of its sections through positional reads.
///
/// Assembly therefore holds one descriptor per chunk, whatever the worker
/// count and fan-in. Each merge source once opened its own descriptor (with
/// a magic read and a seek) per slot: at planet, 32 workers over 299 chunks
/// held up to ~9.6k descriptors, past the common 1024 soft limit. Reading
/// tables, directories and records through the one handle also ties every
/// validated offset to the bytes it describes, even if a path is replaced
/// underneath the run. Completed chunks are never rewritten in place.
///
/// The kernel keeps readahead state per open file, so readers of one chunk
/// now share it where each had a fresh one per slot; the planet measurement
/// is in reference/performance.md, "Where planet assemble waits".
#[derive(Debug)]
pub(super) struct ChunkFile {
    pub(super) path: PathBuf,
    file: File,
    /// The codec the magic was checked against; every reader of this file
    /// decodes with it, never with one supplied separately.
    pub(super) compression: ChunkCompression,
}

impl ChunkFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, buf, offset)
    }
}

/// One section of one chunk file: what the merge reads.
#[derive(Clone, Debug)]
pub(super) struct SectionSource {
    pub(super) chunk: Arc<ChunkFile>,
    pub(super) section: SectionEntry,
}

/// Read and validate a chunk file's section table.
///
/// This in-file table is the only section index. There is deliberately no
/// persisted chunk-store manifest duplicating it: reopening every chunk
/// header at SortReader::new measured 1.6 s of a ~600 s planet build (290
/// chunks), assembly reads each section by offset either way, and a key's
/// valid tile range already follows from the section's partition id. The
/// table is validated against what the writer produces rather than trusted:
/// partitions strictly increase, sections and directories lie back to back
/// from the header end to the file end, and every section holds at least one
/// record. The directories themselves are read only by the hot-partition
/// planner. A file with zero sections (empty input) is valid.
#[allow(clippy::too_many_lines)]
pub(super) fn read_sections(
    path: &Path,
    compression: ChunkCompression,
    order: u8,
) -> Result<(Arc<ChunkFile>, Vec<SectionEntry>), ChunkStoreError> {
    let mut file = File::open(path).map_err(|error| ChunkStoreError::open_path(path, error))?;
    check_magic(&mut file, path, compression, order)?;
    let invalid = |what: String| {
        corrupt(format!(
            "corrupt section table in {}: {what}",
            path.display()
        ))
    };
    let file_len = file.metadata()?.len();
    let mut buf4 = [0u8; 4];
    file.read_exact(&mut buf4).map_err(ChunkStoreError::read)?;
    let section_count = u32::from_le_bytes(buf4);
    if section_count as usize > SORT_PARTITIONS {
        return Err(invalid(format!(
            "{section_count} sections exceed {SORT_PARTITIONS} partitions"
        )));
    }
    let header_end = SECTION_TABLE_START + SECTION_ENTRY_LEN as u64 * u64::from(section_count);
    if header_end > file_len {
        return Err(invalid(format!(
            "{section_count}-section table overruns the {file_len}-byte file"
        )));
    }
    // Bounded by SORT_PARTITIONS entries above.
    let mut table = vec![0u8; section_count as usize * SECTION_ENTRY_LEN];
    file.read_exact(&mut table).map_err(ChunkStoreError::read)?;
    let mut sections: Vec<SectionEntry> = Vec::with_capacity(section_count as usize);
    let (entries, _) = table.as_chunks::<SECTION_ENTRY_LEN>();
    for bytes in entries {
        let partition = le_u32(bytes, 0) as usize;
        let section = SectionEntry {
            partition,
            records: le_u32(bytes, 4),
            raw_bytes: le_u64(bytes, 8),
            data_offset: le_u64(bytes, 16),
            data_end: le_u64(bytes, 24),
            directory_offset: le_u64(bytes, 32),
            directory_count: le_u32(bytes, 40),
        };
        if partition >= SORT_PARTITIONS {
            return Err(invalid(format!("invalid partition {partition}")));
        }
        if let Some(prev) = sections.last()
            && partition <= prev.partition
        {
            return Err(invalid(format!(
                "partition {partition} follows partition {}",
                prev.partition
            )));
        }
        if section.records == 0 {
            return Err(invalid(format!("partition {partition} has zero records")));
        }
        let expected_offset = sections.last().map_or(header_end, |prev| prev.data_end);
        if section.data_offset != expected_offset {
            return Err(invalid(format!(
                "partition {partition} data at {}, expected {expected_offset}",
                section.data_offset
            )));
        }
        if section.data_end <= section.data_offset || section.data_end > file_len {
            return Err(invalid(format!(
                "partition {partition} data [{}, {}) lies outside the {file_len}-byte file",
                section.data_offset, section.data_end
            )));
        }
        let extent = section.data_end - section.data_offset;
        if section.raw_bytes < RECORD_HEADER_LEN * u64::from(section.records)
            || (compression == ChunkCompression::None && extent != section.raw_bytes)
            || (compression != ChunkCompression::None && extent < FRAME_HEADER_LEN as u64)
        {
            return Err(invalid(format!(
                "partition {partition} holds {} records of {} bytes in {extent} bytes",
                section.records, section.raw_bytes
            )));
        }
        let bucket_count = BucketGeometry::of(partition).count as u64;
        if section.directory_count == 0
            || section.directory_count > section.records
            || u64::from(section.directory_count) > bucket_count
        {
            return Err(invalid(format!(
                "partition {partition} directory has {} entries",
                section.directory_count
            )));
        }
        sections.push(section);
    }
    let mut directory_at = sections.last().map_or(header_end, |last| last.data_end);
    for section in &sections {
        if section.directory_offset != directory_at {
            return Err(invalid(format!(
                "partition {} directory at {}, expected {directory_at}",
                section.partition, section.directory_offset
            )));
        }
        directory_at += DIRECTORY_ENTRY_LEN as u64 * u64::from(section.directory_count);
    }
    if directory_at != file_len {
        return Err(invalid(format!(
            "directories end at {directory_at} in a {file_len}-byte file"
        )));
    }
    let chunk = Arc::new(ChunkFile {
        path: path.to_path_buf(),
        file,
        compression,
    });
    Ok((chunk, sections))
}

// ---------------------------------------------------------------------------
// Bucket directories and piece slices
// ---------------------------------------------------------------------------

/// One compressed frame as the directory groups it: every bucket sharing a
/// header offset, and where the next frame (or the section data) begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FrameGroup {
    offset: u64,
    records: u32,
    raw_bytes: u64,
    end: u64,
}

/// A bucket a piece reader owns: every record in it must lie in `tiles`, and
/// the counts must come out exact.
#[derive(Clone, Copy, Debug)]
struct OwnedBucket {
    tiles: (u64, u64),
    records: u32,
    raw_bytes: u64,
}

/// One source's validated bucket directory, read only when its partition is
/// hot enough to split.
pub(crate) struct SectionDirectory {
    source: SectionSource,
    geometry: BucketGeometry,
    entries: Vec<DirectoryEntry>,
    /// Compressed only: the frame group of each entry.
    entry_frame: Vec<usize>,
    frames: Vec<FrameGroup>,
}

#[allow(clippy::too_many_lines)]
pub(super) fn read_directory(source: &SectionSource) -> Result<SectionDirectory, ChunkStoreError> {
    let compression = source.chunk.compression;
    let section = source.section;
    let path = &source.chunk.path;
    let invalid = |what: String| {
        corrupt(format!(
            "corrupt bucket directory for partition {} in {}: {what}",
            section.partition,
            path.display()
        ))
    };
    // At most MAX_BUCKETS entries, checked with the section table, which was
    // read through this same handle with its magic.
    let mut bytes = vec![0u8; section.directory_count as usize * DIRECTORY_ENTRY_LEN];
    source
        .chunk
        .read_exact_at(&mut bytes, section.directory_offset)
        .map_err(ChunkStoreError::read)?;
    let geometry = BucketGeometry::of(section.partition);
    let entries: Vec<DirectoryEntry> = bytes
        .as_chunks::<DIRECTORY_ENTRY_LEN>()
        .0
        .iter()
        .map(DirectoryEntry::decode)
        .collect();

    let (mut records, mut raw_bytes) = (0u64, 0u64);
    let mut entry_frame = Vec::with_capacity(entries.len());
    let mut frames: Vec<FrameGroup> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let prev = index.checked_sub(1).map(|prev| entries[prev]);
        if entry.bucket >= geometry.count || prev.is_some_and(|prev| entry.bucket <= prev.bucket) {
            return Err(invalid(format!(
                "bucket {} out of order or range",
                entry.bucket
            )));
        }
        if entry.records == 0 || entry.raw_bytes < RECORD_HEADER_LEN * u64::from(entry.records) {
            return Err(invalid(format!(
                "bucket {} holds {} records in {} bytes",
                entry.bucket, entry.records, entry.raw_bytes
            )));
        }
        records += u64::from(entry.records);
        raw_bytes = raw_bytes
            .checked_add(entry.raw_bytes)
            .ok_or_else(|| invalid("bucket bytes overflow".into()))?;
        if compression == ChunkCompression::None {
            let expected = prev.map_or(Some(section.data_offset), |prev| {
                prev.offset.checked_add(prev.raw_bytes)
            });
            if Some(entry.offset) != expected || entry.skip_records != 0 || entry.skip_bytes != 0 {
                return Err(invalid(format!(
                    "bucket {} at {} does not follow its predecessor",
                    entry.bucket, entry.offset
                )));
            }
            continue;
        }
        let same_frame = prev.is_some_and(|prev| prev.offset == entry.offset);
        let valid = if same_frame {
            let prev = prev.expect("same frame has a predecessor");
            let skip_bytes = u64::from(prev.skip_bytes) + prev.raw_bytes;
            Some(entry.skip_records) == prev.skip_records.checked_add(prev.records)
                && u64::from(entry.skip_bytes) == skip_bytes
                && skip_bytes < FRAME_TARGET_BYTES
        } else {
            let after = prev.map_or(section.data_offset, |prev| prev.offset);
            entry.skip_records == 0
                && entry.skip_bytes == 0
                && (entry.offset == section.data_offset) == prev.is_none()
                && entry.offset >= after
                && entry.offset.saturating_add(FRAME_HEADER_LEN as u64) <= section.data_end
        };
        if !valid {
            return Err(invalid(format!(
                "bucket {} frame offset {} with prefix {} records, {} bytes is inconsistent",
                entry.bucket, entry.offset, entry.skip_records, entry.skip_bytes
            )));
        }
        if same_frame {
            let frame = frames.last_mut().expect("same frame has a group");
            frame.records += entry.records;
            frame.raw_bytes += entry.raw_bytes;
        } else {
            if let Some(frame) = frames.last_mut() {
                frame.end = entry.offset;
            }
            frames.push(FrameGroup {
                offset: entry.offset,
                records: entry.records,
                raw_bytes: entry.raw_bytes,
                end: section.data_end,
            });
        }
        entry_frame.push(frames.len() - 1);
    }
    if records != u64::from(section.records) || raw_bytes != section.raw_bytes {
        return Err(invalid(format!(
            "buckets hold {records} records of {raw_bytes} bytes; the section declares {} of {}",
            section.records, section.raw_bytes
        )));
    }
    if compression == ChunkCompression::None
        && entries
            .last()
            .is_some_and(|last| last.offset + last.raw_bytes != section.data_end)
    {
        return Err(invalid("buckets do not end at the section end".into()));
    }
    Ok(SectionDirectory {
        source: source.clone(),
        geometry,
        entries,
        entry_frame,
        frames,
    })
}

impl SectionDirectory {
    /// Exact decoded bytes per populated bucket.
    pub(crate) fn bucket_bytes(&self) -> impl Iterator<Item = (usize, u64)> + '_ {
        self.entries
            .iter()
            .map(|entry| (entry.bucket, entry.raw_bytes))
    }

    /// The reader plan for buckets `[cut_start, cut_end)`, or `None` when the
    /// source holds no record there.
    pub(crate) fn slice(&self, cut_start: usize, cut_end: usize) -> Option<SortSourceSlice> {
        let lo = self
            .entries
            .partition_point(|entry| entry.bucket < cut_start);
        let hi = self.entries.partition_point(|entry| entry.bucket < cut_end);
        if lo == hi {
            return None;
        }
        let owned = &self.entries[lo..hi];
        let buckets = owned
            .iter()
            .map(|entry| OwnedBucket {
                tiles: self.geometry.tiles(entry.bucket),
                records: entry.records,
                raw_bytes: entry.raw_bytes,
            })
            .collect();
        let take_records = owned.iter().map(|entry| entry.records).sum();
        let first = owned[0];
        let (end, frames) = if self.source.chunk.compression == ChunkCompression::None {
            let last = owned[owned.len() - 1];
            (last.offset + last.raw_bytes, Vec::new())
        } else {
            let frames = self.frames[self.entry_frame[lo]..=self.entry_frame[hi - 1]].to_vec();
            (frames[frames.len() - 1].end, frames)
        };
        Some(SortSourceSlice {
            source: self.source.clone(),
            start: first.offset,
            end,
            skip_records: first.skip_records,
            skip_bytes: u64::from(first.skip_bytes),
            take_records,
            buckets,
            frames,
        })
    }
}

/// One source's share of a partition piece: the byte extent to read, the
/// in-frame prefix to replay, and the buckets the reader owns.
pub(crate) struct SortSourceSlice {
    pub(super) source: SectionSource,
    start: u64,
    end: u64,
    skip_records: u32,
    skip_bytes: u64,
    pub(super) take_records: u32,
    buckets: Vec<OwnedBucket>,
    frames: Vec<FrameGroup>,
}

// ---------------------------------------------------------------------------
// ChunkReader - reads one section, or one piece of it
// ---------------------------------------------------------------------------

/// The file, bounded to the reader's extent beneath its buffer, so a read
/// never fetches a neighbour's bytes and small sections get small buffers.
type BoundedInput = BufReader<io::Take<TimedFile>>;

/// A merge reader's cursor over its shared chunk file: positional reads from
/// its own offset, each timed beneath the read buffer, the total flushed to
/// `sort_merge_read_wait_ns` on drop (see the counter's doc in `sort/mod.rs`
/// for what it does and does not mean).
struct TimedFile {
    chunk: Arc<ChunkFile>,
    offset: u64,
    wait_ns: u64,
}

impl Read for TimedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let started = std::time::Instant::now();
        // Retried here, at the syscall, so an interruption never surfaces
        // through a frame decoder that has already consumed part of a header.
        let result = loop {
            match std::os::unix::fs::FileExt::read_at(&self.chunk.file, buf, self.offset) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => break result,
            }
        };
        let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.wait_ns = self.wait_ns.saturating_add(ns);
        if let Ok(read) = result {
            self.offset += read as u64;
        }
        result
    }
}

impl Drop for TimedFile {
    fn drop(&mut self) {
        SORT_MERGE_READ_WAIT_NS.fetch_add(self.wait_ns, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A failure inside a compressed frame: a read of the chunk's bytes, which
/// [`ChunkStoreError::read`] classifies, or a decoder's rejection of them.
#[derive(Debug)]
enum FrameError {
    Read(io::Error),
    Corrupt(String),
}

impl FrameError {
    /// A snap decoder failure. snap reports every rejection of its input as
    /// an errno-free `ErrorKind::Other` carrying a `snap::Error`, and passes
    /// errors of the bytes beneath it through unchanged.
    fn snappy(error: io::Error) -> Self {
        if error.raw_os_error().is_none()
            && let Some(rejection) = error
                .get_ref()
                .and_then(|e| e.downcast_ref::<snap::Error>())
        {
            return Self::Corrupt(format!("snappy frame rejected: {rejection}"));
        }
        Self::Read(error)
    }
}

/// One LZ4 frame, parsed here rather than by `lz4_flex::frame::FrameDecoder`.
/// That decoder reports a block header cut short by the end of its input as
/// a clean end of stream, and a zero-size block as no output, so neither its
/// end of stream nor the input it consumed proves the frame reached its
/// EndMark. This reader accepts only a descriptor in [`LZ4_FRAME_PREFIXES`],
/// decodes blocks with the `lz4_flex` block codec, and ends the frame only
/// at an EndMark that is the last four bytes of the frame's extent.
struct Lz4Frame<R> {
    input: io::Take<R>,
    max_block: usize,
    compressed: Vec<u8>,
    decoded: Vec<u8>,
    /// Bytes of `decoded` the current block filled, and how many of them
    /// have been read.
    filled: usize,
    at: usize,
    ended: bool,
}

impl<R: Read> Lz4Frame<R> {
    fn open(mut input: io::Take<R>) -> Result<Self, FrameError> {
        let mut prefix = [0u8; 7];
        input.read_exact(&mut prefix).map_err(FrameError::Read)?;
        let Some(&(_, max_block)) = LZ4_FRAME_PREFIXES.iter().find(|(p, _)| *p == prefix) else {
            return Err(FrameError::Corrupt(format!(
                "lz4 frame descriptor {prefix:02x?} is not one the chunk writer emits"
            )));
        };
        Ok(Self {
            input,
            max_block,
            compressed: vec![0; max_block],
            decoded: vec![0; max_block],
            filled: 0,
            at: 0,
            ended: false,
        })
    }

    /// Decode the next block into `decoded`; false once the EndMark is read.
    fn next_block(&mut self) -> Result<bool, FrameError> {
        if self.ended {
            return Ok(false);
        }
        let mut header = [0u8; 4];
        self.input
            .read_exact(&mut header)
            .map_err(FrameError::Read)?;
        let size = u32::from_le_bytes(header);
        if size == 0 {
            self.ended = true;
            return Ok(false);
        }
        let len = usize::try_from(size & !LZ4_UNCOMPRESSED_BLOCK).unwrap_or(usize::MAX);
        // The encoder writes a block only for buffered data, so an empty
        // block is never its output.
        if len == 0 || len > self.max_block {
            return Err(FrameError::Corrupt(format!(
                "lz4 block declares {len} bytes, outside 1 to {}",
                self.max_block
            )));
        }
        self.filled = if size & LZ4_UNCOMPRESSED_BLOCK != 0 {
            self.input
                .read_exact(&mut self.decoded[..len])
                .map_err(FrameError::Read)?;
            len
        } else {
            self.input
                .read_exact(&mut self.compressed[..len])
                .map_err(FrameError::Read)?;
            match lz4_flex::block::decompress_into(&self.compressed[..len], &mut self.decoded) {
                Ok(0) => return Err(FrameError::Corrupt("lz4 block decodes to nothing".into())),
                Ok(filled) => filled,
                Err(rejection) => {
                    return Err(FrameError::Corrupt(format!(
                        "lz4 block rejected: {rejection}"
                    )));
                }
            }
        };
        self.at = 0;
        Ok(true)
    }

    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), FrameError> {
        while !buf.is_empty() {
            if self.at == self.filled && !self.next_block()? {
                return Err(FrameError::Corrupt(
                    "lz4 frame ends before its declared bytes".into(),
                ));
            }
            let n = buf.len().min(self.filled - self.at);
            buf[..n].copy_from_slice(&self.decoded[self.at..self.at + n]);
            self.at += n;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    /// Once the frame's declared bytes are read: nothing more decodes, the
    /// next block header is the EndMark, and it ends the extent. Only the
    /// header is read: a nonzero one is already corruption, whatever reading
    /// its block would do.
    fn finish(mut self) -> Result<R, FrameError> {
        let mut header = [0xFFu8; 4];
        if self.at == self.filled {
            if self.ended {
                header = [0; 4];
            } else {
                self.input
                    .read_exact(&mut header)
                    .map_err(FrameError::Read)?;
            }
        }
        if header != [0; 4] {
            return Err(FrameError::Corrupt(
                "frame decodes past its declared bytes".into(),
            ));
        }
        if self.input.limit() != 0 {
            return Err(FrameError::Corrupt(
                "lz4 frame's EndMark is not the end of its extent".into(),
            ));
        }
        Ok(self.input.into_inner())
    }
}

enum FrameDecode {
    Lz4(Lz4Frame<BoundedInput>),
    Snappy(snap::read::FrameDecoder<io::Take<BoundedInput>>),
}

impl FrameDecode {
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), FrameError> {
        match self {
            Self::Lz4(frame) => frame.read_exact(buf),
            Self::Snappy(decoder) => decoder.read_exact(buf).map_err(FrameError::snappy),
        }
    }

    /// Prove the frame ended exactly where its extent does and hand back the
    /// input beneath it.
    fn finish(self) -> Result<BoundedInput, FrameError> {
        match self {
            Self::Lz4(frame) => frame.finish(),
            // snap fails on a chunk header or body cut short, so a probe
            // returning nothing means the extent ended on a chunk boundary.
            // Complete padding, skippable chunks and repeated stream
            // identifiers still pass: the writer never emits them, and the
            // decoded bytes are held to the declared records regardless.
            Self::Snappy(mut decoder) => {
                if decoder.read(&mut [0u8; 1]).map_err(FrameError::snappy)? != 0 {
                    return Err(FrameError::Corrupt(
                        "frame decodes past its declared bytes".into(),
                    ));
                }
                let rest = decoder.into_inner();
                if rest.limit() != 0 {
                    return Err(FrameError::Corrupt(
                        "frame decoder stopped before its extent".into(),
                    ));
                }
                Ok(rest.into_inner())
            }
        }
    }
}

struct ActiveFrame {
    decoder: FrameDecode,
    records_left: u32,
    raw_left: u64,
}

/// Owned buckets of a piece reader, checked record by record.
struct PiecePlan {
    buckets: VecDeque<OwnedBucket>,
    frames: VecDeque<FrameGroup>,
}

pub(super) struct ChunkReader {
    compression: ChunkCompression,
    chunk: Arc<ChunkFile>,
    /// The bounded file, except while a compressed frame's decoder holds it.
    input: Option<BoundedInput>,
    frame: Option<ActiveFrame>,
    extent_end: u64,
    pub(super) remaining: u32,
    /// Decoded bytes this reader may still consume, replayed prefix included.
    raw_left: u64,
    // Decompressed record bytes read from this chunk, flushed to
    // SORT_MERGE_BYTES on drop so the per-record path stays atomic-free.
    bytes_read: u64,
    previous_key: SortKey,
    previous_payload_len: Option<usize>,
    tie_buffer: Vec<u8>,
    pub(super) tile_range: (u64, u64),
    plan: Option<PiecePlan>,
}

impl Drop for ChunkReader {
    fn drop(&mut self) {
        SORT_MERGE_BYTES.fetch_add(self.bytes_read, std::sync::atomic::Ordering::Relaxed);
    }
}

// Merge reads rely on kernel readahead. Whole-extent WILLNEED was tried
// and dropped, as described in reference/performance.md.
fn bounded_input(chunk: &Arc<ChunkFile>, start: u64, end: u64) -> BoundedInput {
    let file = TimedFile {
        chunk: Arc::clone(chunk),
        offset: start,
        wait_ns: 0,
    };
    let extent = end - start;
    let capacity = usize::try_from(extent).map_or(READ_BUFFER_BYTES, |extent| {
        extent.clamp(1, READ_BUFFER_BYTES)
    });
    BufReader::with_capacity(capacity, file.take(extent))
}

fn input_position(input: &BoundedInput, extent_end: u64) -> u64 {
    extent_end - input.get_ref().limit() - input.buffer().len() as u64
}

impl ChunkReader {
    fn new(source: &SectionSource, (start, end): (u64, u64), tile_range: (u64, u64)) -> Self {
        Self {
            compression: source.chunk.compression,
            chunk: Arc::clone(&source.chunk),
            input: Some(bounded_input(&source.chunk, start, end)),
            frame: None,
            extent_end: end,
            remaining: source.section.records,
            raw_left: source.section.raw_bytes,
            bytes_read: 0,
            previous_key: SortKey::from_raw(0),
            previous_payload_len: None,
            tie_buffer: Vec::new(),
            tile_range,
            plan: None,
        }
    }

    /// A reader of one whole section, validating the stream against the
    /// section table and ignoring the directory.
    pub(super) fn open_section(source: &SectionSource, tile_range: (u64, u64)) -> Self {
        let section = source.section;
        Self::new(source, (section.data_offset, section.data_end), tile_range)
    }

    /// A reader of a file's only section, with the section's partition range.
    #[cfg(test)]
    pub(super) fn open(
        path: &Path,
        compression: ChunkCompression,
        order: u8,
    ) -> Result<Self, ChunkStoreError> {
        let (chunk, sections) = read_sections(path, compression, order)?;
        let [section] = sections.as_slice() else {
            return Err(corrupt(format!(
                "sort chunk {} holds {} sections, expected one",
                path.display(),
                sections.len()
            )));
        };
        let source = SectionSource {
            chunk,
            section: *section,
        };
        Ok(Self::open_section(
            &source,
            partition_tile_range(section.partition),
        ))
    }

    /// A reader of one piece slice: replay the in-frame prefix, then read
    /// exactly the owned buckets, all within `tile_range`.
    pub(super) fn open_slice(
        slice: &SortSourceSlice,
        tile_range: (u64, u64),
    ) -> Result<Self, ChunkStoreError> {
        let mut reader = Self::new(
            &slice.source,
            (slice.start, slice.end),
            partition_tile_range(slice.source.section.partition),
        );
        reader.remaining = slice.take_records;
        reader.raw_left = slice.skip_bytes
            + slice
                .buckets
                .iter()
                .map(|bucket| bucket.raw_bytes)
                .sum::<u64>();
        reader.plan = Some(PiecePlan {
            buckets: slice.buckets.iter().copied().collect(),
            frames: slice.frames.iter().copied().collect(),
        });
        let first_tile = slice.buckets[0].tiles.0;
        let mut replayed = 0u64;
        for _ in 0..slice.skip_records {
            reader.begin_record()?;
            let key = reader.read_key()?;
            if key.tile().raw() >= first_tile {
                return Err(
                    reader.corrupt("replayed frame prefix reaches the piece's first bucket")
                );
            }
            let len = reader.read_len()?;
            reader.discard(len)?;
            reader.previous_key = key;
            replayed += RECORD_HEADER_LEN + u64::from(len);
            reader.end_record()?;
        }
        if replayed != slice.skip_bytes {
            return Err(reader.corrupt(format!(
                "replayed prefix holds {replayed} bytes, the directory declares {}",
                slice.skip_bytes
            )));
        }
        // The prefix ends at a bucket edge, a strict tile edge: no payload
        // tie crosses it.
        reader.previous_payload_len = None;
        reader.tile_range = tile_range;
        Ok(reader)
    }

    fn corrupt(&self, what: impl std::fmt::Display) -> ChunkStoreError {
        corrupt(format!("sort chunk {}: {what}", self.chunk.path.display()))
    }

    /// Enter the next compressed frame if none is open, checking its inline
    /// header against the extent and, for a piece, the directory's grouping.
    fn begin_record(&mut self) -> Result<(), ChunkStoreError> {
        if self.compression == ChunkCompression::None || self.frame.is_some() {
            return Ok(());
        }
        let mut input = self.input.take().expect("reader input outside a frame");
        let at = input_position(&input, self.extent_end);
        let mut header = [0u8; FRAME_HEADER_LEN];
        input
            .read_exact(&mut header)
            .map_err(ChunkStoreError::read)?;
        let compressed_len = le_u64(&header, 0);
        let raw_bytes = le_u64(&header, 8);
        let records = le_u32(&header, 16);
        let end = (at + FRAME_HEADER_LEN as u64)
            .checked_add(compressed_len)
            .filter(|&end| end <= self.extent_end);
        let Some(end) =
            end.filter(|_| records != 0 && raw_bytes >= RECORD_HEADER_LEN * u64::from(records))
        else {
            return Err(self.corrupt(format!(
                "frame at {at} declares {records} records, {raw_bytes} bytes in {compressed_len}"
            )));
        };
        if let Some(plan) = &mut self.plan {
            let expected = plan.frames.pop_front();
            if expected
                != Some(FrameGroup {
                    offset: at,
                    records,
                    raw_bytes,
                    end,
                })
            {
                return Err(
                    self.corrupt(format!("frame at {at} disagrees with the bucket directory"))
                );
            }
        }
        let decoder = match self.compression {
            ChunkCompression::None => unreachable!(),
            ChunkCompression::Lz4 => FrameDecode::Lz4(
                Lz4Frame::open(input.take(compressed_len))
                    .map_err(|error| self.frame_error(error))?,
            ),
            ChunkCompression::Snappy => {
                FrameDecode::Snappy(snap::read::FrameDecoder::new(input.take(compressed_len)))
            }
        };
        self.frame = Some(ActiveFrame {
            decoder,
            records_left: records,
            raw_left: raw_bytes,
        });
        Ok(())
    }

    /// Prove the frame ended exactly: nothing decodes past its declared
    /// bytes and the frame's own end is where its extent ends.
    fn finish_frame(&mut self) -> Result<(), ChunkStoreError> {
        let frame = self.frame.take().expect("an open frame");
        if frame.raw_left != 0 {
            return Err(self.corrupt("frame holds bytes past its records"));
        }
        let input = frame
            .decoder
            .finish()
            .map_err(|error| self.frame_error(error))?;
        self.input = Some(input);
        Ok(())
    }

    fn frame_error(&self, error: FrameError) -> ChunkStoreError {
        match error {
            FrameError::Read(error) => ChunkStoreError::read(error),
            FrameError::Corrupt(what) => self.corrupt(what),
        }
    }

    fn read_decoded(&mut self, buf: &mut [u8]) -> Result<(), ChunkStoreError> {
        let len = buf.len() as u64;
        self.charge(len)?;
        match &mut self.frame {
            Some(frame) => {
                frame.raw_left -= len;
                let result = frame.decoder.read_exact(buf);
                result.map_err(|error| self.frame_error(error))
            }
            None => self
                .input
                .as_mut()
                .expect("plain reader input")
                .read_exact(buf)
                .map_err(ChunkStoreError::read),
        }
    }

    /// Check `len` more decoded bytes against the reader and frame budgets
    /// before anything is read or allocated for them.
    fn charge(&mut self, len: u64) -> Result<(), ChunkStoreError> {
        let frame_left = self.frame.as_ref().map_or(u64::MAX, |frame| frame.raw_left);
        if len > self.raw_left || len > frame_left {
            return Err(self.corrupt("record runs past its declared section, piece or frame bytes"));
        }
        self.raw_left -= len;
        Ok(())
    }

    fn discard(&mut self, len: u32) -> Result<(), ChunkStoreError> {
        let mut scratch = [0u8; 4096];
        let mut left = len as usize;
        while left > 0 {
            let step = left.min(scratch.len());
            self.read_decoded(&mut scratch[..step])?;
            left -= step;
        }
        Ok(())
    }

    fn read_key(&mut self) -> Result<SortKey, ChunkStoreError> {
        let mut buf = [0u8; 8];
        self.read_decoded(&mut buf)?;
        let key = SortKey::from_raw(u64::from_le_bytes(buf));
        let tile = key.tile().raw();
        let (start, end) = self.tile_range;
        // Check before payload allocation or skipping. Section counts and
        // payload lengths can otherwise carry a reader into another partition.
        if tile < start || tile >= end {
            return Err(self.corrupt(format!(
                "tile id {tile} outside source range [{start}, {end})"
            )));
        }
        if key < self.previous_key {
            return Err(self.corrupt(format!(
                "key {key} follows larger key {}",
                self.previous_key
            )));
        }
        Ok(key)
    }

    fn read_len(&mut self) -> Result<u32, ChunkStoreError> {
        let mut buf4 = [0u8; 4];
        self.read_decoded(&mut buf4)?;
        let len = u32::from_le_bytes(buf4);
        let frame_left = self.frame.as_ref().map_or(u64::MAX, |frame| frame.raw_left);
        if u64::from(len) > self.raw_left || u64::from(len) > frame_left {
            return Err(self.corrupt(format!(
                "payload of {len} bytes runs past its declared section, piece or frame bytes"
            )));
        }
        Ok(len)
    }

    /// Close the record just read: frame completion when it was the frame's
    /// last record.
    fn end_record(&mut self) -> Result<(), ChunkStoreError> {
        let Some(frame) = &mut self.frame else {
            return Ok(());
        };
        frame.records_left -= 1;
        if frame.records_left == 0 {
            self.finish_frame()?;
        }
        Ok(())
    }

    /// Check an owned record against the piece plan's current bucket.
    fn check_bucket(&mut self, tile: u64, bytes: u64) -> Result<(), ChunkStoreError> {
        let Some(plan) = &mut self.plan else {
            return Ok(());
        };
        let Some(bucket) = plan.buckets.front_mut() else {
            return Err(self.corrupt("record past the piece's last bucket"));
        };
        if tile < bucket.tiles.0 || tile >= bucket.tiles.1 || bytes > bucket.raw_bytes {
            let tiles = bucket.tiles;
            return Err(self.corrupt(format!(
                "record in tile {tile} disagrees with its directory bucket [{}, {})",
                tiles.0, tiles.1
            )));
        }
        bucket.records -= 1;
        bucket.raw_bytes -= bytes;
        if bucket.records == 0 {
            if bucket.raw_bytes != 0 {
                return Err(self.corrupt("bucket holds fewer bytes than its directory entry"));
            }
            plan.buckets.pop_front();
        }
        Ok(())
    }

    /// The reader's last record was read: everything it declared must be
    /// consumed, then its buffers are released.
    fn finish_reader(&mut self) -> Result<(), ChunkStoreError> {
        if self.raw_left != 0 {
            return Err(self.corrupt("records end before their declared bytes"));
        }
        if let Some(plan) = &self.plan
            && (!plan.buckets.is_empty() || !plan.frames.is_empty())
        {
            return Err(self.corrupt("piece ends before its directory buckets"));
        }
        match &self.frame {
            // A piece may end inside a frame a later piece finishes.
            Some(_) if self.plan.is_some() => {}
            Some(_) => return Err(self.corrupt("section ends inside a frame")),
            None => {
                let input = self.input.as_ref().expect("reader input outside a frame");
                if input_position(input, self.extent_end) != self.extent_end {
                    return Err(self.corrupt("bytes follow the reader's last record"));
                }
            }
        }
        self.input = None;
        self.frame = None;
        self.tie_buffer = Vec::new();
        Ok(())
    }

    /// Read the next record's payload into `buf`, returning its key and
    /// length. Keep the same buffer and leave its payload prefix unchanged
    /// between calls so equal keys can be checked against the previous record.
    /// Reads reuse initialized storage and return the payload in `buf[..len]`.
    ///
    /// This is the merge's hot path: the per-record allocation it replaced
    /// was about 2.5 billion boxes at planet, each allocated on a reader
    /// thread and freed on another once its batch was encoded.
    pub(super) fn read_record_into<O: RecordOrder>(
        &mut self,
        buf: &mut Vec<u8>,
    ) -> Result<Option<(SortKey, usize)>, ChunkStoreError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        self.begin_record()?;
        let key = self.read_key()?;
        let data_len = self.read_len()?;
        let len = data_len as usize;

        let previous_len = self
            .previous_payload_len
            .filter(|_| key == self.previous_key);
        let mut target = if previous_len.is_some() {
            std::mem::take(&mut self.tie_buffer)
        } else {
            std::mem::take(buf)
        };
        if target.len() < len {
            target.resize(len, 0);
        }
        let read = self.read_decoded(&mut target[..len]);
        if previous_len.is_some() {
            self.tie_buffer = target;
        } else {
            *buf = target;
        }
        read?;
        let payload = if previous_len.is_some() {
            &self.tie_buffer[..len]
        } else {
            &buf[..len]
        };
        O::validate(payload)
            .map_err(|err| ChunkStoreError::new(ChunkStoreErrorKind::Corrupt, err.0))?;
        if let Some(previous_len) = previous_len {
            if record_cmp::<O>(
                key,
                &self.tie_buffer[..len],
                self.previous_key,
                &buf[..previous_len],
            ) == Ordering::Less
            {
                return Err(self.corrupt(format!("payload order regressed for key {key}")));
            }
            std::mem::swap(buf, &mut self.tie_buffer);
        }
        let bytes = RECORD_HEADER_LEN + u64::from(data_len);
        self.check_bucket(key.tile().raw(), bytes)?;
        self.previous_key = key;
        self.previous_payload_len = Some(len);
        self.remaining -= 1;
        self.bytes_read += bytes;
        self.end_record()?;
        if self.remaining == 0 {
            self.finish_reader()?;
        }
        Ok(Some((key, len)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::next_random;
    use crate::tiling::TileId;

    const CODECS: [ChunkCompression; 3] = [
        ChunkCompression::None,
        ChunkCompression::Lz4,
        ChunkCompression::Snappy,
    ];

    fn sources(path: &Path, compression: ChunkCompression) -> Vec<SectionSource> {
        let (chunk, sections) =
            read_sections(path, compression, ByteOrder::TAG).expect("read section table");
        sections
            .into_iter()
            .map(|section| SectionSource {
                chunk: Arc::clone(&chunk),
                section,
            })
            .collect()
    }

    fn drain(reader: &mut ChunkReader) -> Result<Vec<(SortKey, Vec<u8>)>, ChunkStoreError> {
        let mut out = Vec::new();
        let mut buf = Vec::new();
        while let Some((key, len)) = reader.read_record_into::<ByteOrder>(&mut buf)? {
            out.push((key, buf[..len].to_vec()));
        }
        Ok(out)
    }

    fn read_section(source: &SectionSource) -> Result<Vec<(SortKey, Vec<u8>)>, ChunkStoreError> {
        let mut reader =
            ChunkReader::open_section(source, partition_tile_range(source.section.partition));
        drain(&mut reader)
    }

    fn read_slice(
        directory: &SectionDirectory,
        cut_start: usize,
        cut_end: usize,
    ) -> Result<Vec<(SortKey, Vec<u8>)>, ChunkStoreError> {
        let geometry = directory.geometry;
        let Some(slice) = directory.slice(cut_start, cut_end) else {
            return Ok(Vec::new());
        };
        let end = if cut_end == geometry.count {
            geometry.end
        } else {
            geometry.tiles(cut_end).0
        };
        let mut reader = ChunkReader::open_slice(&slice, (geometry.tiles(cut_start).0, end))?;
        drain(&mut reader)
    }

    fn z14_partition() -> usize {
        SortKey::tile_start(TileId::at(14, 0, 0).raw()).partition()
    }

    /// Records spread over a z14 partition, with one tile far larger than a
    /// frame and runs of equal keys, so every codec writes several frames.
    fn piece_fixture(partition: usize) -> Vec<SortRecord> {
        let (start, end) = partition_tile_range(partition);
        let width = end - start;
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let mut records = Vec::new();
        for index in 0..6000usize {
            let tile = start + (index as u64 * 7919) % width;
            let len = usize::try_from(next_random(&mut seed) % 300).expect("small length");
            let data: Vec<u8> = (0..len)
                .map(|byte| u8::try_from((byte + index) % 251).expect("byte"))
                .collect();
            records.push(SortRecord {
                key: SortKey::tile_start(tile),
                data: data.into_boxed_slice(),
            });
        }
        let heavy = start + width / 3;
        for index in 0..300u32 {
            records.push(SortRecord {
                key: SortKey::tile_start(heavy),
                data: vec![u8::try_from(index % 200).expect("byte"); 2500].into_boxed_slice(),
            });
        }
        sort_records_total::<ByteOrder>(&mut records);
        records
    }

    #[test]
    fn sections_round_trip_keys_and_payloads_across_partitions() {
        let mut seed = 0x6a09_e667_f3bc_c909;
        let mut records = Vec::with_capacity(512);
        for index in 0..512 {
            let key = match index {
                0 => 0,
                1 => u64::MAX,
                2 => 1_u64 << 63,
                3 => 1,
                _ => next_random(&mut seed),
            };
            let length = match index {
                0 => 0,
                1 => 1,
                2 => 255,
                3 => 256,
                _ => usize::try_from(next_random(&mut seed) % 4097)
                    .expect("bounded payload length fits usize"),
            };
            let data: Vec<u8> = (0..length)
                .map(|_| {
                    u8::try_from(next_random(&mut seed) & u64::from(u8::MAX))
                        .expect("masked random byte fits u8")
                })
                .collect();
            records.push(SortRecord {
                key: SortKey::from_raw(
                    key % SortKey::tile_start(crate::tiling::PROFILE_ID_END).raw(),
                ),
                data: data.into_boxed_slice(),
            });
        }
        sort_records_total::<ByteOrder>(&mut records);
        let dir = tempfile::Builder::new()
            .prefix("chunk-layout")
            .tempdir_in(".")
            .expect("create sort chunk test directory");
        for (case, compression) in CODECS.into_iter().enumerate() {
            let path = dir.path().join(format!("records-{case}.bin"));
            write_records(records.as_slice(), &path, compression, ByteOrder::TAG)
                .expect("write sort chunk records");
            let mut read = Vec::new();
            for source in sources(&path, compression) {
                read.extend(read_section(&source).expect("read section"));
            }
            assert_eq!(read.len(), records.len());
            for ((key, data), expected) in read.iter().zip(&records) {
                assert_eq!(*key, expected.key);
                assert_eq!(data.as_slice(), expected.data.as_ref());
            }

            // Every section's reader at once over the one shared handle,
            // advanced round-robin: each positional cursor is its own.
            let sources = sources(&path, compression);
            assert!(sources.len() > 1, "fixture spans several sections");
            assert!(
                sources
                    .windows(2)
                    .all(|pair| Arc::ptr_eq(&pair[0].chunk, &pair[1].chunk)),
                "sections of one file share its handle"
            );
            let mut readers: Vec<ChunkReader> = sources
                .iter()
                .map(|source| {
                    ChunkReader::open_section(
                        source,
                        partition_tile_range(source.section.partition),
                    )
                })
                .collect();
            let mut per_section = vec![Vec::new(); readers.len()];
            // One buffer per reader: each reader gets its previous payload
            // back, as its equal-key ordering check requires.
            let mut bufs = vec![Vec::new(); readers.len()];
            let mut live = readers.len();
            while live > 0 {
                live = 0;
                for ((reader, out), buf) in readers.iter_mut().zip(&mut per_section).zip(&mut bufs)
                {
                    if let Some((key, len)) = reader
                        .read_record_into::<ByteOrder>(buf)
                        .expect("interleaved read")
                    {
                        out.push((key, buf[..len].to_vec()));
                        live += 1;
                    }
                }
            }
            assert_eq!(per_section.concat(), read);
        }
    }

    #[test]
    fn piece_slices_concatenate_to_the_whole_section() {
        let dir = tempfile::Builder::new()
            .prefix("piece-slices")
            .tempdir_in(".")
            .expect("create test directory");
        let partition = z14_partition();
        let records = piece_fixture(partition);
        for compression in CODECS {
            let path = dir.path().join("pieces.bin");
            write_records(records.as_slice(), &path, compression, ByteOrder::TAG)
                .expect("write chunk");
            let [source] = sources(&path, compression).try_into().expect("one section");
            let whole = read_section(&source).expect("read whole section");
            assert_eq!(whole.len(), records.len());
            let directory = read_directory(&source).expect("read directory");
            if compression != ChunkCompression::None {
                assert!(directory.frames.len() > 2, "fixture spans several frames");
            }
            let count = directory.geometry.count;
            let heavy_bucket = directory
                .bucket_bytes()
                .max_by_key(|&(_, bytes)| bytes)
                .expect("populated")
                .0;
            for cuts in [
                vec![0, count],
                vec![0, 1, count],
                vec![0, heavy_bucket, heavy_bucket + 1, count],
                vec![0, count / 7, count / 3, count / 2, count - 1, count],
                (0..=32).map(|piece| piece * count / 32).collect(),
            ] {
                let mut concat = Vec::new();
                for pair in cuts.windows(2) {
                    concat.extend(read_slice(&directory, pair[0], pair[1]).expect("read piece"));
                }
                assert_eq!(concat, whole, "{compression:?} cuts {cuts:?}");
            }
        }
    }

    #[test]
    fn piece_readers_refuse_a_directory_the_stream_disagrees_with() {
        let dir = tempfile::Builder::new()
            .prefix("piece-directory")
            .tempdir_in(".")
            .expect("create test directory");
        let partition = z14_partition();
        let records = piece_fixture(partition);
        for compression in CODECS {
            let path = dir.path().join("directory.bin");
            write_records(records.as_slice(), &path, compression, ByteOrder::TAG)
                .expect("write chunk");
            let [source] = sources(&path, compression).try_into().expect("one section");
            let good = fs::read(&path).expect("read chunk");
            // Move one record between the first two buckets' counts: the
            // directory's totals still agree with the section.
            let at = usize::try_from(source.section.directory_offset).expect("offset");
            let mut bytes = good.clone();
            let first = le_u32(&bytes, at + 4);
            let second = le_u32(&bytes, at + DIRECTORY_ENTRY_LEN + 4);
            bytes[at + 4..at + 8].copy_from_slice(&(first + 1).to_le_bytes());
            bytes[at + DIRECTORY_ENTRY_LEN + 4..at + DIRECTORY_ENTRY_LEN + 8]
                .copy_from_slice(&(second - 1).to_le_bytes());
            fs::write(&path, &bytes).expect("write corrupt directory");
            let directory = read_directory(&source);
            let verdict =
                directory.and_then(|directory| read_slice(&directory, 0, directory.geometry.count));
            assert_eq!(
                verdict.expect_err("bucket counts disagree").kind(),
                ChunkStoreErrorKind::Corrupt,
                "{compression:?}"
            );
            fs::write(&path, &good).expect("restore chunk");
        }
    }

    #[test]
    fn compressed_frames_must_match_their_headers_and_end_marks() {
        let dir = tempfile::Builder::new()
            .prefix("frame-checks")
            .tempdir_in(".")
            .expect("create test directory");
        let records: Vec<_> = (0..4u64)
            .map(|index| SortRecord {
                key: SortKey::tile_start(index),
                data: Box::from([7u8, 8, 9]),
            })
            .collect();
        for compression in [ChunkCompression::Lz4, ChunkCompression::Snappy] {
            let path = dir.path().join("frames.bin");
            write_records(records.as_slice(), &path, compression, ByteOrder::TAG)
                .expect("write chunk");
            let good = fs::read(&path).expect("read chunk");
            let all = sources(&path, compression);
            let source = &all[0];
            assert!(read_section(source).is_ok());
            let header = usize::try_from(source.section.data_offset).expect("offset");
            let end = usize::try_from(source.section.data_end).expect("end");
            // The last byte is LZ4's EndMark and the tail of Snappy's last
            // checksummed chunk: a snap rejection is corruption too.
            let patches = vec![
                (header + 16, 2u32.to_le_bytes().to_vec()),
                (end - 1, vec![good[end - 1] ^ 0xFF]),
            ];
            for (at, patch) in patches {
                let mut bytes = good.clone();
                bytes[at..at + patch.len()].copy_from_slice(&patch);
                fs::write(&path, &bytes).expect("write corrupt frame");
                assert_eq!(
                    read_section(source)
                        .expect_err("refuse a damaged frame")
                        .kind(),
                    ChunkStoreErrorKind::Corrupt,
                    "{compression:?} patch at {at}"
                );
            }
            fs::write(&path, &good).expect("restore chunk");
        }
    }

    #[test]
    fn lz4_frame_prefixes_are_what_the_writer_emits() {
        use lz4_flex::frame::BlockSize;
        let sizes = [
            BlockSize::Max64KB,
            BlockSize::Max256KB,
            BlockSize::Max1MB,
            BlockSize::Max4MB,
        ];
        for (size, &(prefix, max_block)) in sizes.into_iter().zip(&LZ4_FRAME_PREFIXES) {
            let mut frame = Vec::new();
            FrameEncoder::with_frame_info(lz4_frame_info().block_size(size), &mut frame)
                .finish()
                .expect("encode an empty frame");
            assert_eq!(frame.len(), 11, "{size:?}");
            assert_eq!(frame[..7], prefix, "{size:?}");
            assert_eq!(frame[7..], [0; 4], "{size:?}");
            assert_eq!(max_block, size_of_block(size), "{size:?}");
        }

        fn size_of_block(size: BlockSize) -> usize {
            match size {
                BlockSize::Max64KB => 64 << 10,
                BlockSize::Max256KB => 256 << 10,
                BlockSize::Max1MB => 1 << 20,
                _ => 4 << 20,
            }
        }
    }

    #[test]
    fn lz4_frames_end_only_at_an_end_mark_ending_their_extent() {
        let data: Vec<u8> = (0..200_000u32)
            .map(|i| ((i % 251) ^ (i / 997)).to_le_bytes()[0])
            .collect();
        let mut good = Vec::new();
        write_compressed_frame(&mut good, ChunkCompression::Lz4, &mut Vec::new(), |w| {
            w.write_all(&data)
        })
        .expect("encode frame");
        let read = |frame: &[u8]| -> Result<Vec<u8>, ChunkStoreErrorKind> {
            let kind = |error| match error {
                FrameError::Read(error) => ChunkStoreError::read(error).kind(),
                FrameError::Corrupt(_) => ChunkStoreErrorKind::Corrupt,
            };
            let mut lz4 = Lz4Frame::open(Read::take(frame, frame.len() as u64)).map_err(kind)?;
            let mut out = vec![0; data.len()];
            lz4.read_exact(&mut out).map_err(kind)?;
            lz4.finish().map_err(kind)?;
            Ok(out)
        };
        assert_eq!(read(&good).expect("writer frame"), data);

        let (body, mark) = good.split_at(good.len() - 4);
        let spliced = |middle: &[u8], tail: &[u8]| [body, middle, tail].concat();
        let mut flagged = good.clone();
        flagged[4] |= 0b100; // content checksum flag
        let mut oversized = good.clone();
        oversized[7..11].copy_from_slice(&(8u32 << 20).to_le_bytes());
        let mut garbled = good.clone();
        garbled[11..40].fill(0xFF);
        let cases = [
            ("one stray byte", spliced(&[1], mark)),
            ("two stray bytes", spliced(&[1, 2], mark)),
            ("three stray bytes", spliced(&[1, 2, 3], mark)),
            ("zero-size block", spliced(&[0, 0, 0, 0x80], mark)),
            ("missing EndMark", body.to_vec()),
            ("bytes after the EndMark", spliced(mark, &[0])),
            ("doubled EndMark", spliced(mark, mark)),
            ("unknown descriptor", flagged),
            ("oversized block", oversized),
            ("garbled block", garbled),
        ];
        for (what, frame) in cases {
            assert_eq!(
                read(&frame).map(|_| ()),
                Err(ChunkStoreErrorKind::Corrupt),
                "{what}"
            );
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn chunk_writer_rejects_oversized_record_counts() {
        struct OversizedSource;

        impl RecordSource for OversizedSource {
            fn len(&self) -> usize {
                usize::try_from(u64::from(u32::MAX) + 1).expect("count fits on 64-bit targets")
            }

            fn record(&self, _: usize) -> (SortKey, &[u8]) {
                panic!("reject oversized count before reading records");
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("chunk-count")
            .tempdir_in(".")
            .expect("create test directory");
        let path = dir.path().join("chunk.bin");
        for compression in CODECS {
            let err = write_records(&OversizedSource, &path, compression, ByteOrder::TAG)
                .expect_err("record count exceeds the wire limit");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(
            chunk_u32(OversizedSource.len(), "payload length")
                .expect_err("payload length exceeds the wire limit")
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn chunk_readers_reject_in_range_order_regressions() {
        let dir = tempfile::Builder::new()
            .prefix("chunk-order")
            .tempdir_in(".")
            .expect("create test directory");
        let path = dir.path().join("chunk.bin");
        for compression in CODECS {
            for (last_key, last_payload) in [(0, &[8][..]), (1, &[6][..])] {
                let first_key = SortKey::from_raw(1);
                let records = [
                    SortRecord {
                        key: first_key,
                        data: Box::from([7u8]),
                    },
                    SortRecord {
                        key: first_key,
                        data: Box::from([7u8]),
                    },
                    SortRecord {
                        key: SortKey::from_raw(last_key),
                        data: Box::from(last_payload),
                    },
                ];
                write_records(records.as_slice(), &path, compression, ByteOrder::TAG)
                    .expect("write out-of-order fixture");

                let mut reader =
                    ChunkReader::open(&path, compression, ByteOrder::TAG).expect("open chunk");
                let mut buf = Vec::new();
                for _ in 0..2 {
                    assert_eq!(
                        reader
                            .read_record_into::<ByteOrder>(&mut buf)
                            .expect("read equal records"),
                        Some((first_key, 1))
                    );
                }
                assert_eq!(
                    reader
                        .read_record_into::<ByteOrder>(&mut buf)
                        .expect_err("reject order regression")
                        .kind(),
                    ChunkStoreErrorKind::Corrupt
                );
            }
        }
    }
}

#[cfg(test)]
mod write_failure_tests {
    use super::*;
    use crate::tiling::TileId;
    use std::cell::Cell;
    use std::io::Cursor;
    use std::rc::Rc;
    use std::sync::Mutex;

    const ENOSPC: i32 = 28;

    fn no_space() -> io::Error {
        io::Error::from_raw_os_error(ENOSPC)
    }

    /// Accepts everything until the writer seeks back to rewrite the section
    /// table, then fails every write. `BufWriter` drains its buffer before
    /// that seek, so the only bytes after it are the section table, which
    /// stays buffered until the chunk's explicit final flush.
    struct FailAfterTableSeek {
        inner: Cursor<Vec<u8>>,
        armed: bool,
        failed_writes: Rc<Cell<usize>>,
    }

    impl Write for FailAfterTableSeek {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.armed && !bytes.is_empty() {
                self.failed_writes.set(self.failed_writes.get() + 1);
                return Err(no_space());
            }
            self.inner.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl Seek for FailAfterTableSeek {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            if to == SeekFrom::Start(SECTION_TABLE_START) {
                self.armed = true;
            }
            self.inner.seek(to)
        }
    }

    /// Small records in two partitions, sorted, so the section table is a
    /// few dozen bytes.
    fn two_partitions() -> (Vec<PayloadRef>, Vec<u8>) {
        let mut payload = Vec::new();
        let mut records = Vec::new();
        for (i, tile) in [TileId::at(14, 16_000, 16_000), TileId::at(14, 3, 5)]
            .into_iter()
            .enumerate()
        {
            for (rank, byte) in [(0u16, 0u8), (1, 1), (2, 2)] {
                let offset = payload.len();
                payload.extend_from_slice(&[if i == 0 { 0xa0 } else { 0xb0 }, byte, 7]);
                records.push(PayloadRef {
                    key: SortKey::new(tile, crate::shortbread::Layer::Ocean, rank),
                    offset,
                    len: 3,
                });
            }
        }
        records.sort_by_key(|record| record.key.raw());
        (records, payload)
    }

    #[test]
    fn a_failing_final_flush_is_the_write_result() {
        let (records, payload) = two_partitions();
        let source = PayloadSource(&records, &payload);
        assert_eq!(
            partition_ranges_by_key(source.len(), |index| source.record(index).0).len(),
            2
        );
        for compression in [ChunkCompression::None, ChunkCompression::Lz4] {
            let failed_writes = Rc::new(Cell::new(0));
            let open = || {
                Ok(FailAfterTableSeek {
                    inner: Cursor::new(Vec::new()),
                    armed: false,
                    failed_writes: Rc::clone(&failed_writes),
                })
            };
            let err = write_records_into(&source, open, compression, ByteOrder::TAG)
                .expect_err("the final flush fails");
            assert_eq!(err.raw_os_error(), Some(ENOSPC), "{compression:?}");
            assert!(failed_writes.get() > 0, "{compression:?} reached the flush");
        }
    }

    /// Fails every non-empty write at or past `fail_from`, a helper lane's
    /// span start.
    struct FailFrom {
        fail_from: u64,
        written: Mutex<Vec<u8>>,
    }

    impl PositionalWrite for FailFrom {
        fn write_all_at(&self, bytes: &[u8], at: u64) -> io::Result<()> {
            if bytes.is_empty() {
                return Ok(());
            }
            if at >= self.fail_from {
                return Err(no_space());
            }
            let mut written = self
                .written
                .lock()
                .map_err(|_| io::Error::other("written lock poisoned"))?;
            let at = usize::try_from(at).map_err(io::Error::other)?;
            written[at..at + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }
    }

    #[test]
    fn a_helper_lane_write_failure_survives_the_join() {
        const LANES: usize = 4;
        const RECORD: u64 = RECORD_HEADER_LEN + 4;
        let count = LANES * 16;
        let payload = vec![0x5au8; count * 4];
        let records: Vec<PayloadRef> = (0..count)
            .map(|i| PayloadRef {
                key: SortKey::tile_start(1),
                offset: i * 4,
                len: 4,
            })
            .collect();
        let source = PayloadSource(&records, &payload);
        let total = RECORD * count as u64;
        let target = FailFrom {
            fail_from: total / LANES as u64,
            written: Mutex::new(vec![0; usize::try_from(total).expect("total")]),
        };
        let err = write_data_lanes(&target, &source, 0, total, LANES)
            .expect_err("a helper lane's write fails");
        assert_eq!(err.raw_os_error(), Some(ENOSPC));
        // Lane 0 wrote its whole span; only the helpers failed.
        let written = target.written.lock().expect("written lock");
        let lane_zero = usize::try_from(total / LANES as u64).expect("span");
        assert!(written[..lane_zero].contains(&0x5a));
    }
}

#[cfg(test)]
mod order_format_tests {
    use super::*;

    #[test]
    fn order_tag_refuses_foreign_store() {
        let dir = tempfile::Builder::new()
            .tempdir_in(".")
            .expect("fixture directory");
        let key = SortKey::from_raw(0);
        let records = [SortRecord {
            key,
            data: Box::from([0]),
        }];
        for compression in [
            ChunkCompression::None,
            ChunkCompression::Lz4,
            ChunkCompression::Snappy,
        ] {
            for (written, foreign) in [
                (ByteOrder::TAG, FeatureOrder::TAG),
                (FeatureOrder::TAG, ByteOrder::TAG),
            ] {
                for whole in [true, false] {
                    let path = if whole {
                        chunk_path(dir.path(), 0, 0)
                    } else {
                        multi_chunk_path(dir.path(), 0)
                    };
                    write_records(&records[..], &path, compression, written)
                        .expect("write tagged chunk");
                    let result = if foreign == ByteOrder::TAG {
                        SortReader::<ByteOrder>::new(std::slice::from_ref(&path), compression).err()
                    } else {
                        SortReader::<FeatureOrder>::new(std::slice::from_ref(&path), compression)
                            .err()
                    };
                    assert_eq!(
                        result.expect("reject different order").kind(),
                        ChunkStoreErrorKind::OrderMismatch
                    );
                    fs::remove_file(&path).expect("remove tested fixture");
                }
            }
        }
        let path = chunk_path(dir.path(), 0, 0);
        fs::write(&path, [1, 0, 0, 0, 0, 0, 0, 0]).expect("write old count prefix");
        let error = ChunkReader::open(&path, ChunkCompression::None, FeatureOrder::TAG)
            .err()
            .expect("reject untagged whole chunk");
        assert_eq!(error.kind(), ChunkStoreErrorKind::Corrupt);
    }

    #[test]
    fn partition_files_must_hold_exactly_their_partition() {
        let dir = tempfile::Builder::new()
            .tempdir_in(".")
            .expect("fixture directory");
        let records = [SortRecord {
            key: SortKey::from_raw(0),
            data: Box::from([0]),
        }];
        let path = chunk_path(dir.path(), 0, 1);
        write_records(&records[..], &path, ChunkCompression::None, ByteOrder::TAG)
            .expect("write misnamed chunk");
        let error =
            SortReader::<ByteOrder>::new(std::slice::from_ref(&path), ChunkCompression::None)
                .err()
                .expect("refuse a partition file holding another partition");
        assert_eq!(error.kind(), ChunkStoreErrorKind::Corrupt);
    }
}
