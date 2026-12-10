//! PMTiles v3 archive writer.
//!
//! Writes clustered PMTiles archives with gzip-compressed directories and
//! metadata, Hilbert-ordered tile IDs and content deduplication. Tile
//! payloads arrive already encoded under the configured tile contract.
//! Supports in-memory and streaming modes for the tile blob and directories.
//!
//! Assembly reports the writer's [`DedupStats`] as `dedup_*` counters. At
//! finalization, the writer emits the dedup index's entry count and estimated
//! bytes, plus directory entry counts and compressed directory sizes.
//!
//! # Archive layout
//!
//! Sections are laid out as `[header][root dir][zeros to 16384][tile data]
//! [metadata][leaf dirs]` - tile data at a fixed offset directly after a
//! reserved 16 KiB init section, directories that depend on the full tile
//! set appended AFTER the data. PMTiles readers locate every section through
//! the header's offset/length fields, so section order is a producer choice;
//! this is the same layout planetiler ships, chosen so streaming mode can
//! write tile data straight into the destination file while tiles arrive.
//! The previous layout (`[header][root][metadata][leaf dirs][tile data]`)
//! forced the whole data section through a temp file and an end-of-run copy
//! into the archive - 14 GB read + 14 GB written again, ~19s, on a
//! north-america run - because the leaf-dir size is unknown until the last
//! tile has been added.
//!
//! The reserved init section is the spec's constraint that the root
//! directory must live in the first 16,384 bytes; `Directory::finish`
//! merges adjacent leaves (doubling the fanout) until the compressed root
//! fits.
//!
//! Leaf directories are encoded and compressed on a dedicated thread while
//! tiles arrive, and held in memory (tens of MB at planet scale), so close
//! only compresses the tail leaf. Raw entries are never spilled to disk.
//! The fixed 16,384 data offset also keeps the data section 4 KiB-aligned
//! for O_DIRECT serving.
//!
//! # One ordered caller, by measurement
//!
//! Dedup, offset assignment and payload writes all run on the one thread
//! that feeds tiles in Hilbert order. A planner that assigns offsets in
//! order while I/O workers write positionally out of order was considered
//! and refused: at planet scale the assemble writer idles more than half
//! the phase waiting for its next in-order batch, assemble workers almost
//! never wait for it, and it finishes a fraction of a second after the last
//! worker leaves its claim loop (reference/performance.md, "The ordered
//! writer is off the critical path"). Positional writes would also have to
//! keep candidate bytes, or wait for earlier writes to land, before the
//! byte comparison that guards every dedup reuse. Reopen on a material
//! `assemble_writer_tail_ns` or claim-window wait attributable to payload
//! I/O, or on output writes shown to slow the merge reads.
//!
//! # Example
//!
//! ```no_run
//! use elivagar::archive::{LonLatBbox, MapCenter, PmtilesConfig, PmtilesWriter};
//!
//! let config = PmtilesConfig::new(
//!     0,
//!     14,
//!     LonLatBbox { west: 8.0, south: 54.5, east: 15.2, north: 57.8 },
//!     MapCenter { lon: 11.5, lat: 56.0, zoom: 7 },
//! )
//! .expect("valid geography");
//! let mut writer = PmtilesWriter::new(config);
//!
//! // Tile IDs must be strictly increasing in Hilbert order.
//! let gzipped_mvt = vec![0u8; 100]; // pre-compressed MVT data
//! writer.add_tile(0, 0, 0, &gzipped_mvt).expect("add tile");
//!
//! writer.write_to(std::path::Path::new("output.pmtiles")).expect("write");
//! ```

use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{self, BufWriter, Cursor, Seek, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;

use super::directory::{WireEntry, decode_directory, encode_directory};
use super::header::{
    Clustering, Compression as HeaderCompression, E7Bbox, E7Center, HEADER_LEN, Header, LonLatBbox,
    MapCenter, Section, TileType,
};
use crate::tiling::TileId;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// PMTiles writer configuration: the archive's zoom range and its header
/// geography. Built only through [`PmtilesConfig::new`], which validates the
/// geography, so a writer never discovers bad coordinates after the tile
/// work is done.
#[derive(Clone, Copy, Debug)]
pub struct PmtilesConfig {
    min_zoom: u8,
    max_zoom: u8,
    bounds: E7Bbox,
    center: E7Center,
}

impl PmtilesConfig {
    /// # Errors
    /// Refuses `min_zoom > max_zoom` and any bounds or center
    /// [`LonLatBbox::to_e7`] / [`MapCenter::to_e7`] refuse.
    pub fn new(
        min_zoom: u8,
        max_zoom: u8,
        bounds: LonLatBbox,
        center: MapCenter,
    ) -> io::Result<Self> {
        if min_zoom > max_zoom {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("PMTiles min zoom {min_zoom} exceeds max zoom {max_zoom}"),
            ));
        }
        Ok(Self {
            min_zoom,
            max_zoom,
            bounds: bounds.to_e7()?,
            center: center.to_e7()?,
        })
    }

    pub fn min_zoom(&self) -> u8 {
        self.min_zoom
    }

    pub fn max_zoom(&self) -> u8 {
        self.max_zoom
    }
}

/// Tile payload format stored in PMTiles tile data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileDataFormat {
    Mvt,
    Mlt,
}

impl TileDataFormat {
    pub(crate) fn header_tile_type(self) -> TileType {
        match self {
            Self::Mvt => TileType::Mvt,
            // Unknown in the header; the metadata carries the mlt marker.
            Self::Mlt => TileType::Unknown,
        }
    }

    fn metadata_format(self) -> &'static str {
        match self {
            Self::Mvt => "pbf",
            Self::Mlt => "mlt",
        }
    }

    pub(crate) fn metadata_payload(self) -> &'static str {
        match self {
            Self::Mvt => "mvt",
            Self::Mlt => "mlt",
        }
    }
}

/// Compression mode for tile payload blobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileDataCompression {
    None,
    Gzip,
    Brotli,
    Zstd,
}

impl TileDataCompression {
    pub(crate) fn header_compression(self) -> HeaderCompression {
        match self {
            Self::None => HeaderCompression::None,
            Self::Gzip => HeaderCompression::Gzip,
            Self::Brotli => HeaderCompression::Brotli,
            Self::Zstd => HeaderCompression::Zstd,
        }
    }

    pub(crate) fn metadata_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Gzip => "gzip",
            Self::Brotli => "brotli",
            Self::Zstd => "zstd",
        }
    }
}

/// Default payload dedup map entry cap used by a new writer. At planet scale,
/// unlimited dedup grows to ~7 GB. Capping at 1M entries keeps the map under
/// ~60 MB while still deduplicating the ocean fill tiles (which are added
/// early and remain cached).
pub const DEFAULT_DEDUP_CAP: usize = 1_000_000;

/// Reserved prologue: header + root directory + zero padding. Tile data
/// starts exactly here. 16,384 is the spec's root-directory window (the root
/// must be contained in the first 16,384 bytes) and is 4 KiB-aligned, which
/// preserves the O_DIRECT-friendly data alignment the old layout computed
/// dynamically.
const INIT_SECTION: u64 = 16384;

/// Compressed root-directory byte budget inside the init section.
#[allow(clippy::cast_possible_truncation)]
const MAX_ROOT_BYTES: usize = INIT_SECTION as usize - HEADER_LEN;

// ---------------------------------------------------------------------------
// Dedup statistics
// ---------------------------------------------------------------------------

/// Counters tracking deduplication behavior for observability.
#[derive(Debug, Default, Clone)]
pub struct DedupStats {
    /// Number of hash-map lookups that found a matching primary hash.
    pub candidates: u64,
    /// Number of tiles that share an already stored payload.
    pub tiles_reused: u64,
    /// Cumulative compressed bytes saved by dedup.
    pub bytes_saved: u64,
    /// Hash matched but compressed length differed.
    pub reject_len_mismatch: u64,
    /// Hash and length matched but secondary fingerprint differed.
    pub reject_fp_mismatch: u64,
    /// Tiles that bypassed dedup insertion because the map hit its cap.
    pub insert_skipped_cap: u64,
    /// Number of times a new entry was added to a bucket that already had entries
    /// (different tiles sharing the same primary hash).
    pub hash_bucket_collisions: u64,
}

impl DedupStats {
    fn record_reuse(&mut self, length: u32, tile_count: u64) {
        self.tiles_reused += tile_count;
        self.bytes_saved += u64::from(length) * tile_count;
    }
}

#[derive(Clone, Copy)]
struct DedupKey {
    hash: u64,
    length: u32,
    fingerprint: u64,
}

/// One retained payload: `(offset, length, fingerprint)`. Private to the
/// index; the RAM-ledger counter in `write_to` sizes it.
type DedupEntry = (u64, u32, u64);

/// One payload equality index shared by individual tiles and tile runs.
///
/// Flat on purpose: almost every key holds exactly one payload, so the first
/// entry per key lives inline in `primary` and only a second distinct
/// payload under the same key allocates a `Vec`, in `overflow`. Lookup
/// probes the inline entry, then the overflow entries in insertion order -
/// the same order the old one-`Vec`-per-key buckets probed - so dedup
/// decisions and placement are unchanged by the layout.
struct DedupIndex {
    primary: FxHashMap<u64, DedupEntry>,
    overflow: FxHashMap<u64, Vec<DedupEntry>>,
    entries: usize,
    cap: usize,
}

impl DedupIndex {
    fn new(cap: usize) -> Self {
        Self {
            primary: FxHashMap::default(),
            overflow: FxHashMap::default(),
            entries: 0,
            cap,
        }
    }

    fn candidates(&self, hash: u64) -> Option<impl Iterator<Item = &DedupEntry>> {
        let first = self.primary.get(&hash)?;
        let rest = self.overflow.get(&hash).into_iter().flatten();
        Some(std::iter::once(first).chain(rest))
    }

    fn push(&mut self, hash: u64, entry: DedupEntry) -> bool {
        match self.primary.entry(hash) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(entry);
                false
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                self.overflow.entry(hash).or_default().push(entry);
                true
            }
        }
    }

    fn lookup(
        &self,
        data: &[u8],
        blob: &TileBlob,
        stats: &mut DedupStats,
    ) -> io::Result<(DedupKey, Option<u64>)> {
        let length = u32::try_from(data.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "tile data exceeds 4 GB"))?;
        let (hash, fingerprint) = dedup_hashes(data);
        let key = DedupKey {
            hash,
            length,
            fingerprint,
        };

        if let Some(candidates) = self.candidates(hash) {
            stats.candidates += 1;
            for &(offset, candidate_length, candidate_fingerprint) in candidates {
                if candidate_length != length {
                    stats.reject_len_mismatch += 1;
                } else if candidate_fingerprint != fingerprint {
                    stats.reject_fp_mismatch += 1;
                } else if blob.matches(offset, data)? {
                    return Ok((key, Some(offset)));
                }
            }
        }

        Ok((key, None))
    }

    fn insert(&mut self, key: DedupKey, offset: u64, stats: &mut DedupStats) {
        if self.entries < self.cap {
            if self.push(key.hash, (offset, key.length, key.fingerprint)) {
                stats.hash_bucket_collisions += 1;
            }
            self.entries += 1;
        } else {
            stats.insert_skipped_cap += 1;
        }
    }

    fn entry_count(&self) -> usize {
        self.entries
    }

    /// Estimated heap bytes: the inline table plus overflow keys, `Vec`
    /// headers and their entries. Dominated by the inline table.
    fn bytes_estimate(&self) -> usize {
        let entry = std::mem::size_of::<DedupEntry>();
        let key = std::mem::size_of::<u64>();
        let overflow_entries: usize = self.overflow.values().map(Vec::len).sum();
        self.primary.len() * (key + entry)
            + self.overflow.len() * (key + std::mem::size_of::<Vec<DedupEntry>>())
            + overflow_entries * entry
    }

    fn release(&mut self) {
        self.primary = FxHashMap::default();
        self.overflow = FxHashMap::default();
        self.entries = 0;
    }

    #[cfg(test)]
    fn inject(&mut self, hash: u64, offset: u64, length: u32, fingerprint: u64) {
        self.push(hash, (offset, length, fingerprint));
        self.entries += 1;
    }
}

/// One XXH3-128 pass over the stored bytes: the low half keys the index,
/// the high half is the fingerprint. Both only select candidates; equality
/// is decided by `TileBlob::matches`. This replaced two SipHash passes that
/// ran over every payload on the single ordered writer thread; XXH3 is an
/// order of magnitude faster, which is why the digest is computed here
/// rather than carried from the encode workers (that would grow every
/// queued batch item to save a cost XXH3 already makes negligible).
#[allow(clippy::cast_possible_truncation)]
fn dedup_hashes(data: &[u8]) -> (u64, u64) {
    let digest = xxhash_rust::xxh3::xxh3_128(data);
    (digest as u64, (digest >> 64) as u64)
}

// ---------------------------------------------------------------------------
// Internal types
// ---------------------------------------------------------------------------

const _: () = assert!(std::mem::size_of::<WireEntry>() == 24);

/// Entry count up to which the directory may be root-only; above it the
/// directory always has leaves.
const MAX_ROOT_ENTRIES: usize = 16384;

/// Entries per leaf directory before any root-fit retry.
const LEAF_SIZE: usize = 4096;

/// Completed leaves queued for the compressor thread. Bounds the raw entries
/// in flight; a full queue blocks the ordered writer until a leaf drains.
const LEAF_QUEUE: usize = 32;

/// Compressed leaf directories in leaf order, plus the root's pointer to
/// each (`run_length` 0, offset relative to the leaf section).
#[derive(Default)]
struct LeafSet {
    blob: Vec<u8>,
    pointers: Vec<WireEntry>,
}

impl LeafSet {
    fn push(&mut self, entries: &[WireEntry]) -> io::Result<()> {
        let compressed = gzip_compress(&encode_directory(entries)?)?;
        self.push_compressed(entries[0].tile_id, &compressed)
    }

    fn push_compressed(&mut self, tile_id: u64, compressed: &[u8]) -> io::Result<()> {
        let length = u32::try_from(compressed.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "PMTiles leaf directory exceeds 4 GiB",
            )
        })?;
        self.pointers.push(WireEntry {
            tile_id,
            offset: self.blob.len() as u64,
            length,
            run_length: 0,
        });
        self.blob.extend_from_slice(compressed);
        Ok(())
    }

    fn root(&self) -> io::Result<Vec<u8>> {
        gzip_compress(&encode_directory(&self.pointers)?)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn leaf(&self, pointer: &WireEntry) -> &[u8] {
        let start = pointer.offset as usize;
        &self.blob[start..start + pointer.length as usize]
    }

    /// Merge adjacent leaf pairs. Leaves start at multiples of the leaf
    /// size, so pair `k` holds exactly the entries of chunk `k` at twice the
    /// size, and the result is byte-identical to chunking every entry afresh
    /// at the doubled size. An unpaired last leaf carries over unchanged.
    fn merge_pairs(&self) -> io::Result<LeafSet> {
        use rayon::prelude::*;

        /// Pairs merged per parallel batch, so a retry holds one batch of
        /// merged leaves beside the two blobs rather than a whole pass.
        const MERGE_BATCH: usize = 256;

        let mut out = LeafSet::default();
        for batch in self.pointers.chunks(2 * MERGE_BATCH) {
            let merged: Vec<io::Result<(u64, Vec<u8>)>> = batch
                .par_chunks(2)
                .map(|pair| {
                    if let [single] = pair {
                        return Ok((single.tile_id, self.leaf(single).to_vec()));
                    }
                    let mut entries = Vec::new();
                    for pointer in pair {
                        let raw =
                            super::gzip_decompress(self.leaf(pointer)).map_err(io::Error::other)?;
                        for decoded in decode_directory(&raw).map_err(io::Error::other)? {
                            entries.push(WireEntry::try_from(decoded)?);
                        }
                    }
                    Ok((
                        pair[0].tile_id,
                        gzip_compress(&encode_directory(&entries)?)?,
                    ))
                })
                .collect();
            for leaf in merged {
                let (tile_id, compressed) = leaf?;
                out.push_compressed(tile_id, &compressed)?;
            }
        }
        Ok(out)
    }
}

/// The compressor thread: encodes and gzips completed leaves in order while
/// assembly is still producing tiles. A dedicated thread rather than rayon,
/// so the ordered writer's backpressure never waits on a pool that assembly
/// work may be holding.
struct LeafWorker {
    sender: Option<SyncSender<Vec<WireEntry>>>,
    handle: Option<JoinHandle<io::Result<LeafSet>>>,
}

impl LeafWorker {
    fn spawn() -> io::Result<Self> {
        let (sender, receiver) = sync_channel::<Vec<WireEntry>>(LEAF_QUEUE);
        let handle = std::thread::Builder::new()
            .name("pmtiles-leaves".into())
            .spawn(move || {
                let mut leaves = LeafSet::default();
                for entries in receiver {
                    leaves.push(&entries)?;
                }
                Ok(leaves)
            })?;
        Ok(Self {
            sender: Some(sender),
            handle: Some(handle),
        })
    }

    /// Queue one leaf. A failed send means the thread has stopped, so the
    /// thread's own error is the one returned.
    fn send(&mut self, entries: Vec<WireEntry>) -> io::Result<()> {
        let sent = self.sender.as_ref().is_some_and(|sender| {
            let _wait = crate::telemetry::wait_span(&crate::telemetry::WAIT.pmtiles_leaf_send);
            sender.send(entries).is_ok()
        });
        if sent {
            return Ok(());
        }
        Err(self
            .join()
            .err()
            .unwrap_or_else(|| io::Error::other("PMTiles leaf compressor stopped")))
    }

    /// Close the queue and collect every leaf. Closing comes first, or the
    /// join would wait on a thread still waiting for more leaves.
    fn join(&mut self) -> io::Result<LeafSet> {
        self.sender = None;
        let handle = self
            .handle
            .take()
            .ok_or_else(|| io::Error::other("PMTiles leaf compressor already joined"))?;
        handle
            .join()
            .map_err(|_| io::Error::other("PMTiles leaf compressor panicked"))?
    }
}

impl Drop for LeafWorker {
    fn drop(&mut self) {
        self.sender = None;
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

/// Directory entries as they complete. The first [`MAX_ROOT_ENTRIES`] stay
/// raw, so a root-only directory needs no decode. The entry after them
/// starts the compressor thread with every full leaf; from then on each leaf
/// is handed off as it fills, so close only compresses the tail leaf and
/// lays out the root. Leaf boundaries are a function of entry index alone,
/// exactly as when the directory was spilled raw and chunked at close.
///
/// Any failure is sticky: an add path can fail after it has written payload
/// bytes or taken the open run, so a writer whose directory failed must not
/// publish.
struct Directory {
    pending: Vec<WireEntry>,
    count: u64,
    leaf_size: usize,
    worker: Option<LeafWorker>,
    failed: bool,
}

impl Directory {
    fn new() -> Self {
        Self::with_leaf_size(LEAF_SIZE)
    }

    /// Tests start small to reach the leaf-size retry without millions of
    /// entries.
    fn with_leaf_size(leaf_size: usize) -> Self {
        assert!(leaf_size > 0, "leaf size must be positive");
        Self {
            pending: Vec::new(),
            count: 0,
            leaf_size,
            worker: None,
            failed: false,
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other(
                "PMTiles directory failed or was finished earlier",
            ));
        }
        Ok(())
    }

    fn append(&mut self, entry: WireEntry) -> io::Result<()> {
        self.check()?;
        let result = self.append_entry(entry);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn append_entry(&mut self, entry: WireEntry) -> io::Result<()> {
        self.pending.push(entry);
        self.count += 1;
        if let Some(worker) = &mut self.worker {
            if self.pending.len() == self.leaf_size {
                let full = std::mem::replace(&mut self.pending, Vec::with_capacity(self.leaf_size));
                worker.send(full)?;
            }
        } else if self.pending.len() > MAX_ROOT_ENTRIES {
            let mut worker = LeafWorker::spawn()?;
            let full_len = self.pending.len() / self.leaf_size * self.leaf_size;
            let mut tail = self.pending.split_off(full_len);
            tail.reserve(self.leaf_size);
            for chunk in self.pending.chunks(self.leaf_size) {
                worker.send(chunk.to_vec())?;
            }
            self.pending = tail;
            self.worker = Some(worker);
        }
        Ok(())
    }

    /// Root-only output when the entries allow it, else leaves, merging
    /// adjacent pairs until the compressed root fits the reserved prologue.
    /// Returns `(root_compressed, leaf_compressed, num_entries)`.
    fn finish(&mut self) -> io::Result<(Vec<u8>, Vec<u8>, u64)> {
        self.check()?;
        self.failed = true;
        let pending = std::mem::take(&mut self.pending);
        let mut leaves = if let Some(mut worker) = self.worker.take() {
            if !pending.is_empty() {
                worker.send(pending)?;
            }
            worker.join()?
        } else {
            let root = gzip_compress(&encode_directory(&pending)?)?;
            if root.len() <= MAX_ROOT_BYTES {
                return Ok((root, Vec::new(), self.count));
            }
            let mut leaves = LeafSet::default();
            for chunk in pending.chunks(self.leaf_size) {
                leaves.push(chunk)?;
            }
            leaves
        };
        loop {
            let root = leaves.root()?;
            if root.len() <= MAX_ROOT_BYTES {
                return Ok((root, leaves.blob, self.count));
            }
            if leaves.pointers.len() <= 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "PMTiles root directory cannot fit the init section",
                ));
            }
            leaves = leaves.merge_pairs()?;
        }
    }
}

/// A fresh sibling file an archive is built in before it is published by
/// rename. Opened with `create_new` under a per-process unique name, so it
/// can never alias an existing inode - not a stale partial, not a hard link
/// or symlink planted at a predictable name, not another writer's partial.
/// Removed on drop unless published (best effort), so a failed or abandoned
/// write does not normally leave it behind.
struct Partial {
    path: PathBuf,
    published: bool,
}

impl Partial {
    fn create(output_path: &Path) -> io::Result<(Self, File)> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // A name left by a crashed process with a reused pid is skipped, not
        // fatal; `create_new` is what guarantees no existing file is opened.
        loop {
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut name = output_path.as_os_str().to_owned();
            name.push(format!(".partial-{}-{n}", std::process::id()));
            let path = PathBuf::from(name);
            match File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok((
                        Self {
                            path,
                            published: false,
                        },
                        file,
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Rename the (already closed) partial over `path`.
    fn publish(mut self, path: &Path) -> io::Result<()> {
        std::fs::rename(&self.path, path)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        if !self.published {
            drop(std::fs::remove_file(&self.path));
        }
    }
}

/// A seekable archive sink shared by in-memory and streaming writers.
/// Streaming keeps tile data at its final offset in the partial archive;
/// the memory sink uses a Cursor for tests and small outputs.
///
/// Both modes publish by renaming a fresh sibling over the output path and
/// close every writable handle first, so no archive this crate writes ever
/// truncates or rewrites an existing inode. That is what keeps a reader
/// that memory-maps a previous archive at the same path (the ocean
/// artifact, `ocean/artifact.rs`) sound against this crate's archive writes.
enum BlobSink {
    Memory(Cursor<Vec<u8>>),
    File {
        writer: BufWriter<File>,
        partial: Partial,
    },
}

impl BlobSink {
    #[allow(clippy::cast_possible_truncation)]
    fn memory() -> Self {
        let mut cursor = Cursor::new(vec![0_u8; INIT_SECTION as usize]);
        cursor.set_position(INIT_SECTION);
        Self::Memory(cursor)
    }

    fn finish(self, path: &Path) -> io::Result<()> {
        match self {
            Self::Memory(cursor) => {
                let (partial, file) = Partial::create(path)?;
                let mut writer = BufWriter::with_capacity(1 << 20, file);
                writer.write_all(cursor.get_ref())?;
                drop(
                    writer
                        .into_inner()
                        .map_err(io::IntoInnerError::into_error)?,
                );
                partial.publish(path)
            }
            Self::File { writer, partial } => {
                drop(
                    writer
                        .into_inner()
                        .map_err(io::IntoInnerError::into_error)?,
                );
                partial.publish(path)
            }
        }
    }
}

impl Write for BlobSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Memory(cursor) => cursor.write(buf),
            Self::File { writer, .. } => writer.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Memory(cursor) => cursor.flush(),
            Self::File { writer, .. } => writer.flush(),
        }
    }
}

impl Seek for BlobSink {
    fn seek(&mut self, position: io::SeekFrom) -> io::Result<u64> {
        match self {
            Self::Memory(cursor) => cursor.seek(position),
            Self::File { writer, .. } => writer.seek(position),
        }
    }
}

/// Tile data and the trailing archive sections share one seekable sink.
struct TileBlob {
    sink: BlobSink,
    data_length: u64,
}

impl TileBlob {
    /// Whether the stored payload at `offset` is exactly `data`.
    ///
    /// A candidate outside the stored data, or bytes that differ, is a miss.
    /// A failed read of already-flushed output is an error, never a miss: a
    /// swallowed read fault would store the payload again and silently move
    /// placement away from what successful I/O produces.
    fn matches(&self, offset: u64, data: &[u8]) -> io::Result<bool> {
        let length = data.len() as u64;
        if offset > self.data_length || length > self.data_length - offset {
            return Ok(false);
        }
        let offset = INIT_SECTION + offset;

        match &self.sink {
            BlobSink::Memory(cursor) => Ok(usize::try_from(offset).is_ok_and(|start| {
                cursor
                    .get_ref()
                    .get(start..)
                    .is_some_and(|bytes| bytes.starts_with(data))
            })),
            BlobSink::File { writer, .. } => {
                // During tile insertion the write buffer holds the tail of the
                // archive. Check it in place and read any earlier bytes without
                // flushing the buffer or moving the file's write position.
                let buffered = writer.buffer();
                let buffered_offset = INIT_SECTION + self.data_length - buffered.len() as u64;
                if offset >= buffered_offset {
                    // Within the write buffer, so it fits `usize`.
                    let start =
                        usize::try_from(offset - buffered_offset).map_err(io::Error::other)?;
                    return Ok(buffered[start..].starts_with(data));
                }

                // At most `data.len()`, so it fits `usize`.
                let disk_len = usize::try_from(length.min(buffered_offset - offset))
                    .map_err(io::Error::other)?;
                if !buffered.starts_with(&data[disk_len..]) {
                    return Ok(false);
                }
                file_bytes_match(writer.get_ref(), offset, &data[..disk_len])
            }
        }
    }
}

/// Compare `data` against flushed output at `offset`. The range lies wholly
/// below the write buffer, so every byte was written; a read error,
/// `UnexpectedEof` included, is a fault and propagates.
fn file_bytes_match(file: &File, mut offset: u64, data: &[u8]) -> io::Result<bool> {
    let mut buffer = [0; 4096];
    for chunk in data.chunks(buffer.len()) {
        let bytes = &mut buffer[..chunk.len()];
        file.read_exact_at(bytes, offset)?;
        if &*bytes != chunk {
            return Ok(false);
        }
        offset += chunk.len() as u64;
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Accumulates tiles and writes a PMTiles v3 archive.
///
/// Tile IDs must increase strictly in Hilbert order across calls to
/// [`add_tile()`](Self::add_tile) and [`add_run()`](Self::add_run).
/// Duplicate tile contents are automatically deduplicated by comparing bytes
/// after filtering candidates by compressed length and an XXH3-128 digest.
///
/// Two storage modes are available:
/// - [`new()`](Self::new) - in-memory (tile data in a `Vec`). Best for small
///   extracts and tests.
/// - [`new_streaming()`](Self::new_streaming) - file-backed (tile data
///   streamed to disk). Required for planet-scale runs to avoid multi-GB RAM
///   usage.
pub struct PmtilesWriter {
    config: PmtilesConfig,
    tile_data_format: TileDataFormat,
    tile_data_compression: TileDataCompression,
    source_pbf_filename: Option<String>,
    osmosis_replication_timestamp: Option<i64>,
    metadata_extensions: MetadataExtensions,
    /// The producer's description of the tileset (name, type, declared
    /// layers). The writer knows no schema; without one the document
    /// declares no layers and carries no name or type.
    tileset: Option<Tileset>,
    /// Exact metadata supplied by an archive-preserving rewrite.  This is
    /// intentionally narrow: normal production writes always compose metadata.
    metadata_verbatim: Option<String>,
    /// Seekable archive sink with tile data appended at the fixed data offset.
    blob: TileBlob,
    /// Total number of tiles addressed (including deduped references).
    num_addressed: u64,
    /// Current run being built (flushed when a new non-extending tile arrives).
    current_run: Option<WireEntry>,
    /// Directory entries, compressed into leaves as they complete.
    directory: Directory,
    /// Shared payload equality index for individual tiles and tile runs.
    dedup: DedupIndex,
    /// Number of unique tile contents (after dedup).
    unique_count: u64,
    /// Dedup behavior counters.
    dedup_stats: DedupStats,
    /// Last tile ID accepted, including the end of an accepted run.
    last_tile_id: Option<u64>,
}

impl PmtilesWriter {
    /// Total tiles added (including deduped references).
    pub fn tile_count(&self) -> u64 {
        self.num_addressed
    }

    /// Unique tile data blobs (after dedup).
    pub fn unique_tile_count(&self) -> u64 {
        self.unique_count
    }

    /// Dedup behavior counters for observability.
    pub fn dedup_stats(&self) -> &DedupStats {
        &self.dedup_stats
    }

    /// Set source PBF filename to include in PMTiles metadata JSON.
    pub fn set_source_pbf_filename(&mut self, filename: impl Into<String>) {
        self.source_pbf_filename = Some(filename.into());
    }

    /// Set OSM replication timestamp (seconds since UNIX epoch) for metadata JSON.
    pub fn set_osmosis_replication_timestamp(&mut self, ts: i64) {
        self.osmosis_replication_timestamp = Some(ts);
    }

    /// Set tile payload format/compression contract written into PMTiles header + metadata.
    pub fn set_tile_contract(
        &mut self,
        tile_data_format: TileDataFormat,
        tile_data_compression: TileDataCompression,
    ) {
        self.tile_data_format = tile_data_format;
        self.tile_data_compression = tile_data_compression;
    }

    /// Add the durable ocean artifact identity to archive metadata.
    pub(crate) fn set_ocean_artifact_metadata(
        &mut self,
        key: crate::ocean::OceanArtifactKey,
    ) -> io::Result<()> {
        if self.metadata_extensions.ocean_artifact.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive metadata already has ocean_artifact",
            ));
        }
        self.metadata_extensions.ocean_artifact = Some(key);
        Ok(())
    }

    /// Add the run's provenance member to archive metadata.
    /// Provenance owns this member's schema; the writer only composes it.
    pub(crate) fn set_elivagar_metadata(&mut self, value: serde_json::Value) -> io::Result<()> {
        if !value.is_object() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "elivagar metadata must be an object",
            ));
        }
        if self.metadata_extensions.elivagar.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive metadata already has elivagar",
            ));
        }
        self.metadata_extensions.elivagar = Some(value);
        Ok(())
    }

    /// Describe the tileset: its `name`, `type` and declared `vector_layers`.
    ///
    /// The schema is the producer's; the writer only intersects each declared
    /// layer's zoom range with the archive's and drops layers that miss it.
    pub fn set_tileset(&mut self, tileset: Tileset) {
        self.tileset = Some(tileset);
    }

    /// Preserve an existing metadata document during an archive rewrite.
    ///
    /// The corpus mutation instrument uses this so its output remains under
    /// exactly the source archive's provenance contract. This selects the
    /// verbatim document and ignores the writer's structured metadata fields.
    pub fn set_metadata_verbatim(&mut self, json: String) {
        self.metadata_verbatim = Some(json);
    }
}

impl PmtilesWriter {
    /// Create an in-memory writer (tile data kept in a Vec).
    pub fn new(config: PmtilesConfig) -> Self {
        PmtilesWriter {
            config,
            tile_data_format: TileDataFormat::Mvt,
            tile_data_compression: TileDataCompression::Gzip,
            source_pbf_filename: None,
            osmosis_replication_timestamp: None,
            metadata_extensions: MetadataExtensions::default(),
            tileset: None,
            metadata_verbatim: None,
            blob: TileBlob {
                sink: BlobSink::memory(),
                data_length: 0,
            },
            num_addressed: 0,
            current_run: None,
            directory: Directory::new(),
            dedup: DedupIndex::new(DEFAULT_DEDUP_CAP),
            unique_count: 0,
            dedup_stats: DedupStats::default(),
            last_tile_id: None,
        }
    }

    /// Create a streaming writer. Tile data is written directly into a fresh
    /// `<output_path>.partial-<pid>-<n>` sibling at its final archive offset;
    /// `write_to()` completes the prologue and renames it to `output_path`.
    ///
    /// # Errors
    /// Returns `io::Error` if creating the partial file fails.
    pub fn new_streaming(config: PmtilesConfig, output_path: &Path) -> io::Result<Self> {
        let (partial, file) = Partial::create(output_path)?;
        let mut writer = BufWriter::with_capacity(1 << 20, file); // 1 MB buffer
        // Reserve the init section (header + root + zeros); the zeros between
        // the root's end and INIT_SECTION are written now so write_to() never
        // has to pad, only to overwrite the front.
        #[allow(clippy::cast_possible_truncation)]
        writer.write_all(&vec![0_u8; INIT_SECTION as usize])?;

        Ok(PmtilesWriter {
            config,
            tile_data_format: TileDataFormat::Mvt,
            tile_data_compression: TileDataCompression::Gzip,
            source_pbf_filename: None,
            osmosis_replication_timestamp: None,
            metadata_extensions: MetadataExtensions::default(),
            tileset: None,
            metadata_verbatim: None,
            blob: TileBlob {
                sink: BlobSink::File { writer, partial },
                data_length: 0,
            },
            num_addressed: 0,
            current_run: None,
            directory: Directory::new(),
            dedup: DedupIndex::new(DEFAULT_DEDUP_CAP),
            unique_count: 0,
            dedup_stats: DedupStats::default(),
            last_tile_id: None,
        })
    }

    /// Add a tile. `data` must already match the configured format and compression.
    /// Tile IDs MUST be strictly increasing in Hilbert order.
    /// Returns `true` if unique, `false` if deduplicated.
    ///
    /// # Errors
    /// Returns `io::Error` if the coordinates are invalid, the tile ID is not
    /// increasing, the payload is too large, a streaming file write fails, or
    /// a streaming read-back that verifies a dedup candidate fails.
    #[hotpath::measure]
    pub fn add_tile(&mut self, z: u8, x: u32, y: u32, data: &[u8]) -> io::Result<bool> {
        let tile_id = TileId::from_coord(z, x, y)?;
        self.add_tile_id(tile_id, data)
    }

    /// [`add_tile`](Self::add_tile) for a caller that already holds the
    /// tile's Hilbert id, skipping the coordinate round trip.
    ///
    /// # Errors
    /// As [`add_tile`](Self::add_tile), less the coordinate validation.
    #[hotpath::measure]
    pub fn add_tile_id(&mut self, tile_id: TileId, data: &[u8]) -> io::Result<bool> {
        self.directory.check()?;
        let tile_id = tile_id.raw();
        self.check_tile_order(tile_id)?;
        let (key, duplicate_offset) = self.dedup.lookup(data, &self.blob, &mut self.dedup_stats)?;

        if let Some(offset) = duplicate_offset {
            self.dedup_stats.record_reuse(key.length, 1);
            self.push_dir_entry(tile_id, offset, key.length)?;
            self.last_tile_id = Some(tile_id);
            return Ok(false);
        }

        let offset = self.blob.data_length;
        self.blob.sink.write_all(data)?;
        self.blob.data_length += u64::from(key.length);

        self.dedup.insert(key, offset, &mut self.dedup_stats);
        self.push_dir_entry(tile_id, offset, key.length)?;
        self.unique_count += 1;
        self.last_tile_id = Some(tile_id);
        Ok(true)
    }

    /// Add a consecutive run sharing one compressed payload. This deliberately
    /// preserves intra-run sharing even after the global dedup insertion cap.
    /// Tile IDs in this run and all previous calls must be strictly increasing.
    ///
    /// Every call hashes, probes and byte-verifies its payload, even when the
    /// caller copies the same ocean artifact blob again. Carrying the source
    /// blob identity in and mapping it to its output offset was weighed on
    /// 2026-12-02 and refused: below the cap it changes no byte and only saves
    /// writer CPU, and the writer is off the critical path (planet writer tail
    /// 0.13 s of a 113 s assemble, reference/performance.md "The ordered
    /// writer is off the critical path"); past the cap its byte saving is an
    /// unmeasured subset of the whole cap cost (777 MB, 1.2 percent of planet
    /// in 2026-08), while a map over the world artifact holds about 9M
    /// entries. Reopen on a measured byte count of cap-missed repeat artifact
    /// copies, summed once per coalesced copy, or a writer on the critical
    /// path.
    ///
    /// # Errors
    /// Returns `io::Error` for a zero run, a run reaching past the last
    /// addressable tile id, a non-increasing tile ID, a payload that is too
    /// large, a streaming write failure, or a failed streaming read-back that
    /// verifies a dedup candidate.
    #[hotpath::measure]
    pub fn add_run(&mut self, tile_id: TileId, run_length: u32, data: &[u8]) -> io::Result<bool> {
        self.directory.check()?;
        if run_length == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PMTiles run length must be non-zero",
            ));
        }
        let tile_id = tile_id.raw();
        let run_end = tile_id
            .checked_add(u64::from(run_length))
            .filter(|&end| end <= crate::tiling::ARCHIVE_ID_END)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "PMTiles tile ID run reaches past the last addressable tile",
                )
            })?;
        self.check_tile_order(tile_id)?;
        let (key, duplicate_offset) = self.dedup.lookup(data, &self.blob, &mut self.dedup_stats)?;

        let (offset, stored) = if let Some(offset) = duplicate_offset {
            self.dedup_stats
                .record_reuse(key.length, u64::from(run_length));
            (offset, false)
        } else {
            let offset = self.blob.data_length;
            self.blob.sink.write_all(data)?;
            self.blob.data_length += u64::from(key.length);
            self.dedup.insert(key, offset, &mut self.dedup_stats);
            self.unique_count += 1;
            (offset, true)
        };
        self.push_dir_run(tile_id, run_length, offset, key.length)?;
        self.last_tile_id = Some(run_end - 1);
        if stored && run_length > 1 {
            self.dedup_stats
                .record_reuse(key.length, u64::from(run_length - 1));
        }
        Ok(stored)
    }

    fn check_tile_order(&self, tile_id: u64) -> io::Result<()> {
        if let Some(previous) = self.last_tile_id
            && tile_id <= previous
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "PMTiles tile IDs must be strictly increasing: got {tile_id} after {previous}"
                ),
            ));
        }
        Ok(())
    }

    /// Complete the PMTiles archive at `path`.
    ///
    /// In-memory mode writes the whole archive to a fresh sibling of `path`
    /// in one pass. Streaming mode appends metadata and leaf directories
    /// after the already-in-place tile data and patches the header and root
    /// into the reserved init section of its partial. Both then close the
    /// file and rename it over `path` - so the archive appears at `path`
    /// only when complete, an existing file at `path` is replaced by a new
    /// inode rather than rewritten (a reader mapping the old one keeps valid
    /// pages), and in streaming mode `path` must be on the same filesystem
    /// as the `output_path` given to [`new_streaming`](Self::new_streaming)
    /// (they are the same path in every production caller). Consumes the
    /// writer, so a published archive can never be written through again.
    ///
    /// # Errors
    /// Returns `io::Error` if file creation, directory encoding, writing, or
    /// the final rename fails.
    #[hotpath::measure]
    pub fn write_to(mut self, path: &Path) -> io::Result<()> {
        // RAM-ledger snapshot of the dedup map at its final (largest) size,
        // taken before it is dropped. The byte figure is an estimate that
        // ignores hash-table load-factor slack.
        crate::telemetry::emit_counter_usize("pmtiles_dedup_entries", self.dedup.entry_count());
        crate::telemetry::emit_counter_usize(
            "pmtiles_dedup_bytes_est",
            self.dedup.bytes_estimate(),
        );

        // Free dedup map - no longer needed after all tiles are added.
        self.dedup.release();

        // Leaves were compressed while tiles arrived; close sends the tail
        // leaf and lays out the root.
        let (root_bytes, leaf_bytes, num_entries) = self.finalize_directories()?;
        crate::telemetry::emit_counter_u64("pmtiles_dir_entries", num_entries);
        crate::telemetry::emit_counter_usize("pmtiles_root_dir_bytes", root_bytes.len());
        crate::telemetry::emit_counter_usize("pmtiles_leaf_dirs_bytes", leaf_bytes.len());
        let metadata_json = if let Some(metadata) = &self.metadata_verbatim {
            metadata.as_bytes().to_vec()
        } else {
            build_metadata(
                &self.config,
                self.tile_data_format,
                self.tile_data_compression,
                self.source_pbf_filename.as_deref(),
                self.osmosis_replication_timestamp,
                &self.metadata_extensions,
                self.tileset.as_ref(),
            )?
        };
        let metadata_compressed = gzip_compress(&metadata_json)?;

        let data_length = self.blob.data_length;

        // Layout: [header 127] [root_dir] [zeros to INIT_SECTION] [tile_data]
        // [metadata] [leaf_dirs]. finalize_directories() guarantees the root
        // fits the init section; the assert is the layout's load-bearing
        // invariant, not a recoverable condition.
        let root_dir_offset = HEADER_LEN as u64;
        let root_dir_length = root_bytes.len() as u64;
        assert!(
            root_bytes.len() <= MAX_ROOT_BYTES,
            "root directory ({root_dir_length} B) exceeds the init section"
        );
        let data_offset = INIT_SECTION;
        let metadata_offset = data_offset + data_length;
        let metadata_length = metadata_compressed.len() as u64;
        let leaf_dirs_offset = metadata_offset + metadata_length;
        let leaf_dirs_length = leaf_bytes.len() as u64;

        let header = Header {
            root_dir: Section {
                offset: root_dir_offset,
                length: root_dir_length,
            },
            metadata: Section {
                offset: metadata_offset,
                length: metadata_length,
            },
            leaf_dirs: Section {
                offset: leaf_dirs_offset,
                length: leaf_dirs_length,
            },
            tile_data: Section {
                offset: data_offset,
                length: data_length,
            },
            addressed_tiles: self.num_addressed,
            tile_entries: num_entries,
            tile_contents: self.unique_count,
            clustering: Clustering::Clustered,
            internal_compression: HeaderCompression::Gzip,
            tile_compression: self.tile_data_compression.header_compression(),
            tile_type: self.tile_data_format.header_tile_type(),
            min_zoom: self.config.min_zoom,
            max_zoom: self.config.max_zoom,
            bounds: self.config.bounds,
            center: self.config.center,
        }
        .encode();

        self.blob.sink.seek(io::SeekFrom::Start(metadata_offset))?;
        self.blob.sink.write_all(&metadata_compressed)?;
        self.blob.sink.write_all(&leaf_bytes)?;
        self.blob.sink.seek(io::SeekFrom::Start(0))?;
        self.blob.sink.write_all(&header)?;
        self.blob.sink.write_all(&root_bytes)?;
        self.blob.sink.flush()?;
        self.blob.sink.finish(path)
    }
}

// ---------------------------------------------------------------------------
// PmtilesWriter private helpers
// ---------------------------------------------------------------------------

impl PmtilesWriter {
    /// Flush the current run-length entry to the dir store.
    fn flush_run(&mut self) -> io::Result<()> {
        if let Some(run) = self.current_run.take() {
            self.directory.append(run)?;
        }
        Ok(())
    }

    /// Record a directory entry, extending the current run if possible.
    fn push_dir_entry(&mut self, tile_id: u64, offset: u64, length: u32) -> io::Result<()> {
        self.num_addressed += 1;
        if let Some(run) = self.current_run.as_mut()
            && run.tile_id.checked_add(u64::from(run.run_length)) == Some(tile_id)
            && offset == run.offset
            && length == run.length
            && let Some(merged_length) = run.run_length.checked_add(1)
        {
            run.run_length = merged_length;
            return Ok(());
        }
        // Flush old run if any, then start new one
        self.flush_run()?;
        self.current_run = Some(WireEntry {
            tile_id,
            offset,
            length,
            run_length: 1,
        });
        Ok(())
    }

    fn push_dir_run(
        &mut self,
        tile_id: u64,
        run_length: u32,
        offset: u64,
        length: u32,
    ) -> io::Result<()> {
        if let Some(run) = &mut self.current_run
            && run.tile_id.checked_add(u64::from(run.run_length)) == Some(tile_id)
            && offset == run.offset
            && length == run.length
            && let Some(merged_length) = run.run_length.checked_add(run_length)
        {
            self.num_addressed += u64::from(run_length);
            run.run_length = merged_length;
            return Ok(());
        }
        self.num_addressed += u64::from(run_length);
        self.flush_run()?;
        self.current_run = Some(WireEntry {
            tile_id,
            offset,
            length,
            run_length,
        });
        Ok(())
    }

    /// Collect all directory entries, flushing the current run. Only while
    /// they are all still raw, i.e. before the leaf compressor starts.
    #[cfg(test)]
    fn collect_dir_entries(&mut self) -> io::Result<Vec<WireEntry>> {
        self.flush_run()?;
        if self.directory.worker.is_some() {
            return Err(io::Error::other("directory entries already compressed"));
        }
        Ok(self.directory.pending.clone())
    }

    /// Override the dedup map capacity. Caps the payload dedup map's entry
    /// count; tile content is identical under any cap - what changes is how
    /// many duplicate payload copies the archive stores, and the map's RAM
    /// (a few tens of bytes per entry). A cap of zero prevents new map entries. Existing
    /// entries remain eligible for lookups, so set zero before adding tiles to
    /// disable tile-to-tile deduplication from the start. Run entries still
    /// share one payload across their addressed tile range.
    ///
    /// The cap stays a plain count on purpose. Zero is not a sentinel here:
    /// it is a capacity of zero entries, handled by the same insert-if-below
    /// arithmetic as any other cap, so an `Off`/`Cap(n)` policy enum would
    /// describe a mode the writer does not have. Only the pipeline's
    /// `TilegenConfig::dedup_cap` is `Option<NonZeroUsize>`, because there
    /// `None` means "the default".
    pub fn set_dedup_cap(&mut self, cap: usize) {
        self.dedup.cap = cap;
    }

    /// Inject a dedup entry with specific hash/fingerprint values (test-only).
    /// Used to test candidate rejection without needing real hash collisions.
    #[cfg(test)]
    fn inject_dedup_entry(&mut self, hash1: u64, offset: u64, length: u32, fp2: u64) {
        self.dedup.inject(hash1, offset, length, fp2);
    }

    /// Compute the primary hash and secondary fingerprint for the given data (test-only).
    /// Returns (hash1, hash2).
    #[cfg(test)]
    fn compute_dedup_hashes(data: &[u8]) -> (u64, u64) {
        dedup_hashes(data)
    }

    /// Build root and leaf directory bytes. Returns
    /// `(root_compressed, leaf_compressed, num_entries)`.
    #[hotpath::measure]
    fn finalize_directories(&mut self) -> io::Result<(Vec<u8>, Vec<u8>, u64)> {
        self.flush_run()?;
        self.directory.finish()
    }
}

// ---------------------------------------------------------------------------
// Gzip compression helper
// ---------------------------------------------------------------------------

/// Directories and metadata gzip at flate2's default level 6.
fn gzip_compress(data: &[u8]) -> io::Result<Vec<u8>> {
    super::gzip_compress(data, DIRECTORY_GZIP_LEVEL)
}

const DIRECTORY_GZIP_LEVEL: u32 = 6;

// ---------------------------------------------------------------------------
// Metadata JSON
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MetadataExtensions {
    ocean_artifact: Option<crate::ocean::OceanArtifactKey>,
    elivagar: Option<serde_json::Value>,
}

/// The producer's description of a tileset, written into the metadata
/// document's `name`, `type` and `vector_layers` members.
///
/// The container writer knows no tile schema: which layers exist, what the
/// tileset is called and whether it is a base layer are the producer's
/// policy, handed in through [`PmtilesWriter::set_tileset`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tileset {
    pub name: String,
    /// The TileJSON `type` member, e.g. `baselayer` or `overlay`.
    pub layer_type: String,
    /// Declared layers in document order.
    pub vector_layers: Vec<VectorLayer>,
}

/// One declared layer: its id and the lowest zoom it appears at. The
/// advertised range is this intersected with the archive's zoom range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorLayer {
    pub id: String,
    pub min_zoom: u8,
    /// TileJSON field names and types (String, Number, Boolean).
    pub fields: std::collections::BTreeMap<String, String>,
}

/// The archive's JSON schema and serialization live together here, inside
/// the writer. The schema-specific inputs (tileset name, type and layer set,
/// the ocean artifact key, the provenance member) are producer policy handed
/// in through the writer's setters; the writer contributes only container
/// facts (payload format and compression, the archive zoom range and the
/// clamp of each layer to it). A separate `archive::metadata` module was
/// weighed and refused, since moving the document alone would add a hop
/// without moving ownership. The read side stays `serde_json::Value`. Field
/// declaration order preserves the existing wire order, and the two optional
/// extension keys are distinct fields, so the composed document cannot emit
/// either key twice.
mod metadata {
    use super::{MetadataExtensions, PmtilesConfig, TileDataCompression, TileDataFormat, Tileset};
    use serde::Serialize;
    use std::io;

    #[derive(Serialize)]
    struct MetadataDocument<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
        format: &'static str,
        tile_payload_format: &'static str,
        tile_compression: &'static str,
        #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
        layer_type: Option<&'a str>,
        minzoom: u8,
        maxzoom: u8,
        vector_layers: Vec<VectorLayer<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_pbf: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        osmosis_replication_timestamp: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        ocean_artifact: Option<&'a crate::ocean::OceanArtifactKey>,
        #[serde(skip_serializing_if = "Option::is_none")]
        elivagar: Option<&'a serde_json::Value>,
    }

    #[derive(Serialize)]
    struct VectorLayer<'a> {
        id: &'a str,
        fields: &'a std::collections::BTreeMap<String, String>,
        minzoom: u8,
        maxzoom: u8,
    }

    pub(super) fn build(
        config: &PmtilesConfig,
        tile_data_format: TileDataFormat,
        tile_data_compression: TileDataCompression,
        source_pbf_filename: Option<&str>,
        osmosis_replication_timestamp: Option<i64>,
        extensions: &MetadataExtensions,
        tileset: Option<&Tileset>,
    ) -> io::Result<Vec<u8>> {
        let document = MetadataDocument {
            name: tileset.map(|t| t.name.as_str()),
            format: tile_data_format.metadata_format(),
            tile_payload_format: tile_data_format.metadata_payload(),
            tile_compression: tile_data_compression.metadata_value(),
            layer_type: tileset.map(|t| t.layer_type.as_str()),
            minzoom: config.min_zoom,
            maxzoom: config.max_zoom,
            // Each layer advertises its own zoom range intersected with the
            // archive's; a layer whose range misses the archive's entirely
            // has no tiles and is not advertised.
            vector_layers: tileset
                .map(|t| t.vector_layers.as_slice())
                .unwrap_or_default()
                .iter()
                .map(|layer| VectorLayer {
                    id: &layer.id,
                    fields: &layer.fields,
                    minzoom: layer.min_zoom.max(config.min_zoom),
                    maxzoom: config.max_zoom,
                })
                .filter(|layer| layer.minzoom <= layer.maxzoom)
                .collect(),
            source_pbf: source_pbf_filename,
            osmosis_replication_timestamp,
            ocean_artifact: extensions.ocean_artifact.as_ref(),
            elivagar: extensions.elivagar.as_ref(),
        };
        serde_json::to_vec(&document).map_err(io::Error::other)
    }
}

fn build_metadata(
    config: &PmtilesConfig,
    tile_data_format: TileDataFormat,
    tile_data_compression: TileDataCompression,
    source_pbf_filename: Option<&str>,
    osmosis_replication_timestamp: Option<i64>,
    metadata_extensions: &MetadataExtensions,
    tileset: Option<&Tileset>,
) -> io::Result<Vec<u8>> {
    metadata::build(
        config,
        tile_data_format,
        tile_data_compression,
        source_pbf_filename,
        osmosis_replication_timestamp,
        metadata_extensions,
        tileset,
    )
}

// ---------------------------------------------------------------------------
// Tests (see writer_tests.rs)
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "writer_tests.rs"]
mod tests;
