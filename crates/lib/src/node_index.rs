//! OSM node coordinate lookup for resolving way node references.
//!
//! [`NodeStore`] and [`NodeStoreReader`] dispatch to one of two private
//! backends. Sorted input uses the compact in-memory store and requires
//! ascending node IDs. The pipeline uses the flat mmap store for unsorted
//! input only with `--allow-unsafe-flat-index`. The mapping uses default
//! advice. With `LocationsOnWays`, the pipeline skips the node index.
//!
//! Writes come either one node at a time or as [`NodeSegment`]s that node
//! workers build in parallel, one per block, and the store applies in file
//! order; see `sorted` for why that keeps the build off a single owner.
//!
//! Resolving way references by an external join (requests partitioned by
//! node id, merge-joined against the sorted nodes, results permuted back to
//! each way) instead of this resident index was weighed and not built. The
//! case it wins, raw input whose index does not fit in memory or whose
//! lookups stay random, is the one `pbfhogg add-locations-to-ways` already
//! serves with exactly that join, writing the locations-on-ways input the
//! production pipeline reads and that skips this index. On country extracts
//! its request and result streams scale with way references (about 68M on
//! denmark) against a compact store of about 52M nodes. The preprocessing
//! differs from this path in two ways: it refuses missing nodes (or zero-
//! fills them under `--ignore-missing-nodes`) where this path drops and
//! counts each missing reference, and its node scanner refuses a scaled
//! coordinate outside i32 where the element accessors narrow it.

use std::fs::File;
use std::io;
use std::path::Path;

use memmap2::{Mmap, MmapMut};

mod sorted;

use sorted::{SortedReader, SortedStore};

/// An OSM node identifier. Legacy APIs still accept `i64`; the typed methods
/// use this wrapper so node IDs are distinct from other integer keys.
///
/// Negative values can be wrapped for compatibility with those legacy APIs.
/// Stores reject them on writes and return no match on reads.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NodeId(i64);

impl NodeId {
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    pub const fn as_i64(self) -> i64 {
        self.0
    }

    fn as_nonnegative_u64(self) -> Option<u64> {
        u64::try_from(self.0).ok()
    }
}

impl From<i64> for NodeId {
    fn from(raw: i64) -> Self {
        Self::new(raw)
    }
}

impl From<NodeId> for i64 {
    fn from(node_id: NodeId) -> Self {
        node_id.as_i64()
    }
}

/// A node coordinate in signed degrees scaled by 10^7, ordered latitude first.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LatLonE7 {
    pub lat: i32,
    pub lon: i32,
}

impl LatLonE7 {
    pub const fn new(lat: i32, lon: i32) -> Self {
        Self { lat, lon }
    }
}

impl From<(i32, i32)> for LatLonE7 {
    fn from((lat, lon): (i32, i32)) -> Self {
        Self::new(lat, lon)
    }
}

impl From<LatLonE7> for (i32, i32) {
    fn from(coord: LatLonE7) -> Self {
        (coord.lat, coord.lon)
    }
}

const _: () = assert!(std::mem::size_of::<LatLonE7>() == 8);

const ENTRY_SIZE: u64 = 8; // 4 bytes lat_e7 + 4 bytes lon_e7
const GROW_INCREMENT: u64 = 1_073_741_824; // 1 GB
const MAX_FLAT_INDEX_SIZE: u64 = 16 * 1024 * 1024 * 1024; // 16 GB safety cap

// XOR mask applied to stored coordinates so that (0,0) on disk means "unset"
// while a real node at lat=0, lon=0 stores as non-zero.
// 0x55555555 = 1431655765 E7 = 143.17° - outside valid latitude range [-90°, 90°],
// so no real coordinate pair can XOR to (0, 0).
#[allow(clippy::cast_possible_wrap)]
const COORD_XOR: i32 = 0x5555_5555_u32 as i32;

/// A node the store refused to record, or an operational failure growing it.
///
/// Every variant except the two I/O ones is a property of the input's node
/// IDs - negative, out of order for the sorted store, or too large for the
/// flat store's guardrail or address arithmetic - so the run classes them as
/// rejected input. The I/O variants keep their `io::Error` as the source.
#[derive(Debug)]
pub enum NodeStoreError {
    /// A negative node ID; both backends address by non-negative IDs.
    NegativeId { node_id: i64 },
    /// The sorted store saw an ID not strictly above the previous one.
    NotIncreasing { node_id: i64, previous: i64 },
    /// The flat store would need more than its safety cap for this ID.
    SafetyCap {
        node_id: i64,
        needed_bytes: u64,
        cap_bytes: u64,
    },
    /// The ID's byte offset does not fit the flat store's address space.
    OffsetOverflow { node_id: i64 },
    /// The sorted store addresses groups densely by ID, so it refuses IDs at
    /// or above `limit` rather than size its directory by them.
    IdCap { node_id: i64, limit: u64 },
    /// Extending the flat index file failed.
    Grow(io::Error),
    /// Remapping the extended flat index failed.
    Remap(io::Error),
}

impl NodeStoreError {
    /// True for the variants that reject the input's node IDs.
    #[must_use]
    pub fn is_input_rejection(&self) -> bool {
        !matches!(self, Self::Grow(_) | Self::Remap(_))
    }
}

impl std::fmt::Display for NodeStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const GB: f64 = 1024.0 * 1024.0 * 1024.0;
        match self {
            Self::NegativeId { node_id } => {
                write!(f, "node IDs must be non-negative, got {node_id}")
            }
            Self::NotIncreasing { node_id, previous } => write!(
                f,
                "sorted node store needs strictly increasing node IDs, got {node_id} after \
                 {previous}; the PBF is not actually sorted (drop --force-sorted, or sort it \
                 with `pbfhogg sort input.pbf -o sorted.pbf`)"
            ),
            #[allow(clippy::cast_precision_loss)]
            Self::SafetyCap {
                node_id,
                needed_bytes,
                cap_bytes,
            } => write!(
                f,
                "flat node index safety cap exceeded: requested {:.1} GB for node_id={node_id} \
                 (cap: {:.1} GB). Input is likely unsorted. Use a sorted PBF, run \
                 `pbfhogg sort input.pbf -o sorted.pbf`, or use --force-sorted only if the PBF \
                 is actually sorted.",
                *needed_bytes as f64 / GB,
                *cap_bytes as f64 / GB,
            ),
            Self::OffsetOverflow { node_id } => {
                write!(f, "node_id={node_id} overflows the flat node index offset")
            }
            Self::IdCap { node_id, limit } => write!(
                f,
                "node_id={node_id} is beyond the sorted node store's range (IDs below {limit})"
            ),
            Self::Grow(_) => f.write_str("failed to grow the flat node index file"),
            Self::Remap(_) => f.write_str("failed to remap the flat node index"),
        }
    }
}

impl std::error::Error for NodeStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Grow(err) | Self::Remap(err) => Some(err),
            _ => None,
        }
    }
}

struct FlatNodeIndexInner {
    file: File,
    mmap: MmapMut,
    file_len: u64,
    max_file_size: Option<u64>,
    node_count: u64,
}

impl FlatNodeIndexInner {
    /// Create a new writable node index file at `path`.
    ///
    /// The flat mmap backend sets no madvise hints.
    fn create(path: &Path) -> io::Result<Self> {
        Self::create_internal(path, Some(MAX_FLAT_INDEX_SIZE))
    }

    /// Create a new writable node index file at `path` with no safety cap.
    ///
    /// This is intentionally unsafe and should only be used when callers
    /// explicitly opt in to bypass guardrails.
    fn create_unbounded(path: &Path) -> io::Result<Self> {
        Self::create_internal(path, None)
    }

    fn create_internal(path: &Path, max_file_size: Option<u64>) -> io::Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;

        let file_len = GROW_INCREMENT;
        file.set_len(file_len)?;

        let mmap = unsafe { MmapMut::map_mut(&file)? };

        Ok(FlatNodeIndexInner {
            file,
            mmap,
            file_len,
            max_file_size,
            node_count: 0,
        })
    }

    /// Write coordinates for a node. Grows the file if needed.
    /// Negative node IDs are invalid and rejected, matching `SortedNodeStore`.
    /// Write coordinates using a typed node identifier.
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    fn put_id(&mut self, node_id: NodeId, coord: LatLonE7) -> Result<(), NodeStoreError> {
        let raw = node_id.as_i64();
        let id = node_id
            .as_nonnegative_u64()
            .ok_or(NodeStoreError::NegativeId { node_id: raw })?;
        let offset = id
            .checked_mul(ENTRY_SIZE)
            .ok_or(NodeStoreError::OffsetOverflow { node_id: raw })?;
        let needed = offset
            .checked_add(ENTRY_SIZE)
            .ok_or(NodeStoreError::OffsetOverflow { node_id: raw })?;

        if let Some(max_file_size) = self.max_file_size
            && needed > max_file_size
        {
            return Err(NodeStoreError::SafetyCap {
                node_id: raw,
                needed_bytes: needed,
                cap_bytes: max_file_size,
            });
        }

        if needed > self.file_len {
            // Grow in 1 GB increments until large enough.
            let missing = needed - self.file_len;
            let mut increments = missing / GROW_INCREMENT;
            if !missing.is_multiple_of(GROW_INCREMENT) {
                increments += 1;
            }
            let new_len = increments
                .checked_mul(GROW_INCREMENT)
                .and_then(|growth| self.file_len.checked_add(growth))
                .ok_or(NodeStoreError::OffsetOverflow { node_id: raw })?;
            // The mapping must cover the whole slot, so an ID past the
            // address space is input the flat store cannot represent.
            usize::try_from(new_len)
                .map_err(|_| NodeStoreError::OffsetOverflow { node_id: raw })?;
            self.file.set_len(new_len).map_err(NodeStoreError::Grow)?;
            self.mmap = unsafe { MmapMut::map_mut(&self.file).map_err(NodeStoreError::Remap)? };

            self.file_len = new_len;
        }

        let off = offset as usize;
        self.mmap[off..off + 4].copy_from_slice(&(coord.lat ^ COORD_XOR).to_le_bytes());
        self.mmap[off + 4..off + 8].copy_from_slice(&(coord.lon ^ COORD_XOR).to_le_bytes());
        self.node_count += 1;
        Ok(())
    }

    /// Read coordinates for a node. Returns None if entry is unset (all zeros).
    /// Read coordinates using a typed node identifier.
    fn get_id(&self, node_id: NodeId) -> Option<LatLonE7> {
        get_from_mmap(&self.mmap, self.file_len, node_id)
    }

    /// Convert to a read-only reader after all nodes have been written.
    /// Consumes the writable index - no more `put()` calls are possible.
    ///
    /// The returned `NodeIndexReader` wraps a read-only `Mmap` which is `Sync`,
    /// allowing safe concurrent reads from rayon worker threads.
    fn into_reader(self) -> io::Result<FlatNodeIndexReaderInner> {
        let file_len = self.file_len;
        let node_count = self.node_count;
        let mmap = self.mmap.make_read_only()?;
        Ok(FlatNodeIndexReaderInner {
            mmap,
            file_len,
            node_count,
        })
    }
}

/// Shared get logic for both NodeIndex and NodeIndexReader.
#[allow(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::unwrap_used
)]
fn get_from_mmap(mmap: &[u8], file_len: u64, node_id: NodeId) -> Option<LatLonE7> {
    let offset = node_id.as_nonnegative_u64()?.checked_mul(ENTRY_SIZE)?;
    let needed = offset.checked_add(ENTRY_SIZE)?;

    if needed > file_len {
        return None;
    }

    let off = offset as usize;
    // Infallible: slices are exactly 4 bytes by construction.
    let lat_raw = i32::from_le_bytes(mmap[off..off + 4].try_into().unwrap());
    let lon_raw = i32::from_le_bytes(mmap[off + 4..off + 8].try_into().unwrap());

    if lat_raw == 0 && lon_raw == 0 {
        None
    } else {
        Some(LatLonE7::new(lat_raw ^ COORD_XOR, lon_raw ^ COORD_XOR))
    }
}

/// Read-only node coordinate index. Safe for concurrent reads from rayon threads
/// (`Mmap` is `Sync + Send`).
///
/// Created from `NodeIndex::into_reader()` after all nodes have been written.
struct FlatNodeIndexReaderInner {
    mmap: Mmap,
    file_len: u64,
    node_count: u64,
}

impl FlatNodeIndexReaderInner {
    /// Read coordinates using a typed node identifier.
    fn get_id(&self, node_id: NodeId) -> Option<LatLonE7> {
        get_from_mmap(&self.mmap, self.file_len, node_id)
    }
}

// ---------------------------------------------------------------------------
// Unified NodeStore / NodeStoreReader API
// ---------------------------------------------------------------------------

#[allow(clippy::large_enum_variant)]
enum NodeStoreBackend {
    Flat(FlatNodeIndexInner),
    Sorted(SortedStore),
}

/// One run of nodes (a node block), built off the store's owner by a
/// [`NodeSegmentBuilder`] and applied with [`NodeStore::apply_segment`] in
/// file order.
pub struct NodeSegment {
    backend: SegmentBackend,
}

enum SegmentBackend {
    /// Chunks encoded by the builder; the seam to the previous run is
    /// checked when applied.
    Sorted(sorted::Segment),
    /// Puts replayed in order when applied, so the flat store's own checks
    /// and its last-write-wins on a repeated id follow file order.
    Flat(Vec<(NodeId, LatLonE7)>),
}

/// Builds [`NodeSegment`]s for one store's backend; reusable across runs.
pub struct NodeSegmentBuilder {
    backend: SegmentBuilderBackend,
}

enum SegmentBuilderBackend {
    Sorted(Box<sorted::SegmentBuilder>),
    Flat(Vec<(NodeId, LatLonE7)>),
}

impl NodeSegmentBuilder {
    /// Add the run's next node. The sorted backend checks the id contract
    /// within the run here (non-negative, strictly increasing, below its
    /// cap); after an error the caller stops the run and applies what was
    /// built. The flat backend checks at apply time and never fails here.
    pub fn push(&mut self, node_id: NodeId, coord: LatLonE7) -> Result<(), NodeStoreError> {
        match &mut self.backend {
            SegmentBuilderBackend::Sorted(builder) => builder.push(node_id, coord),
            SegmentBuilderBackend::Flat(puts) => {
                puts.push((node_id, coord));
                Ok(())
            }
        }
    }

    /// The run built so far; the builder is left empty for the next run.
    pub fn take(&mut self) -> NodeSegment {
        let backend = match &mut self.backend {
            SegmentBuilderBackend::Sorted(builder) => SegmentBackend::Sorted(builder.take()),
            SegmentBuilderBackend::Flat(puts) => SegmentBackend::Flat(std::mem::take(puts)),
        };
        NodeSegment { backend }
    }
}

/// Unified node store for the write phase. Backend types stay private.
pub struct NodeStore {
    backend: NodeStoreBackend,
}

impl NodeStore {
    /// Create a store for node IDs in strictly ascending order.
    pub fn new_sorted() -> Self {
        Self {
            backend: NodeStoreBackend::Sorted(SortedStore::new()),
        }
    }

    /// A segment builder for this store's backend.
    pub fn segment_builder(&self) -> NodeSegmentBuilder {
        let backend = match &self.backend {
            NodeStoreBackend::Flat(_) => SegmentBuilderBackend::Flat(Vec::new()),
            NodeStoreBackend::Sorted(_) => SegmentBuilderBackend::Sorted(Box::default()),
        };
        NodeSegmentBuilder { backend }
    }

    /// Apply the next run in file order: the result is the store sequential
    /// puts of the same nodes would build, and the first error is the one
    /// they would have met, given that a run's builder stopped at its own
    /// first error.
    ///
    /// # Panics
    ///
    /// On a segment built for the other backend, which only a builder from
    /// another store can produce.
    pub fn apply_segment(&mut self, segment: NodeSegment) -> Result<(), NodeStoreError> {
        match (&mut self.backend, segment.backend) {
            (NodeStoreBackend::Sorted(store), SegmentBackend::Sorted(segment)) => {
                store.apply(segment)
            }
            (NodeStoreBackend::Flat(idx), SegmentBackend::Flat(puts)) => {
                for (node_id, coord) in puts {
                    idx.put_id(node_id, coord)?;
                }
                Ok(())
            }
            _ => panic!("node segment applied to a store of the other backend"),
        }
    }

    /// Create a direct-addressed flat store with its 16 GB safety cap.
    pub fn create_flat(path: &Path) -> io::Result<Self> {
        Ok(Self {
            backend: NodeStoreBackend::Flat(FlatNodeIndexInner::create(path)?),
        })
    }

    /// Compatibility constructor for the flat node-index API.
    pub fn create(path: &Path) -> io::Result<Self> {
        Self::create_flat(path)
    }

    /// Create a direct-addressed flat store without a size safety cap.
    ///
    /// This is intentionally unsafe and should only be used when callers
    /// explicitly opt in to bypass guardrails.
    pub fn create_flat_unbounded(path: &Path) -> io::Result<Self> {
        Ok(Self {
            backend: NodeStoreBackend::Flat(FlatNodeIndexInner::create_unbounded(path)?),
        })
    }

    /// Compatibility constructor for the unbounded flat node-index API.
    pub fn create_unbounded(path: &Path) -> io::Result<Self> {
        Self::create_flat_unbounded(path)
    }

    /// Legacy tuple-coordinate writer.
    pub fn put(&mut self, node_id: i64, lat_e7: i32, lon_e7: i32) -> Result<(), NodeStoreError> {
        self.put_id(NodeId::new(node_id), lat_e7, lon_e7)
    }

    /// Store coordinates using a typed node identifier.
    pub fn put_id(
        &mut self,
        node_id: NodeId,
        lat_e7: i32,
        lon_e7: i32,
    ) -> Result<(), NodeStoreError> {
        self.put_coord_id(node_id, LatLonE7::new(lat_e7, lon_e7))
    }

    /// Store a typed coordinate using a typed node identifier.
    #[inline]
    pub fn put_coord_id(&mut self, node_id: NodeId, coord: LatLonE7) -> Result<(), NodeStoreError> {
        match &mut self.backend {
            NodeStoreBackend::Flat(idx) => idx.put_id(node_id, coord),
            NodeStoreBackend::Sorted(store) => store.put_id(node_id, coord),
        }
    }

    /// Legacy tuple-coordinate lookup while the store is being built.
    pub fn get(&self, node_id: i64) -> Option<(i32, i32)> {
        self.get_id(NodeId::new(node_id))
    }

    /// Look up coordinates using a typed node identifier.
    pub fn get_id(&self, node_id: NodeId) -> Option<(i32, i32)> {
        self.get_coord_id(node_id).map(Into::into)
    }

    /// Look up a typed coordinate using a typed node identifier.
    pub fn get_coord_id(&self, node_id: NodeId) -> Option<LatLonE7> {
        match &self.backend {
            NodeStoreBackend::Flat(idx) => idx.get_id(node_id),
            NodeStoreBackend::Sorted(store) => store.get_id(node_id),
        }
    }

    /// Convert to a read-only store after all nodes have been written.
    pub fn into_reader(self) -> io::Result<NodeStoreReader> {
        let backend = match self.backend {
            NodeStoreBackend::Flat(idx) => NodeStoreReaderBackend::Flat(idx.into_reader()?),
            NodeStoreBackend::Sorted(store) => NodeStoreReaderBackend::Sorted(store.into_reader()),
        };
        Ok(NodeStoreReader { backend })
    }
}

/// Statistics available from either node-store backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NodeStoreStats {
    /// Successful puts. Valid OSM input uses each node ID once.
    pub node_count: u64,
    /// Sorted backend groups; the flat backend has no group hierarchy.
    pub group_count: Option<usize>,
}

enum NodeStoreReaderBackend {
    Flat(FlatNodeIndexReaderInner),
    Sorted(SortedReader),
}

/// Unified read-only node store for parallel lookup.
///
/// The backend enum is matched directly on each lookup. This preserves static
/// dispatch without a per-lookup trait-object call.
pub struct NodeStoreReader {
    backend: NodeStoreReaderBackend,
}

impl NodeStoreReader {
    /// Legacy tuple-coordinate lookup.
    #[inline]
    pub fn get(&self, node_id: i64) -> Option<(i32, i32)> {
        self.get_id(NodeId::new(node_id))
    }

    /// Look up coordinates using a typed node identifier.
    #[inline]
    pub fn get_id(&self, node_id: NodeId) -> Option<(i32, i32)> {
        self.get_coord_id(node_id).map(Into::into)
    }

    /// Look up a typed coordinate using a typed node identifier.
    #[inline]
    pub fn get_coord_id(&self, node_id: NodeId) -> Option<LatLonE7> {
        match &self.backend {
            NodeStoreReaderBackend::Flat(reader) => reader.get_id(node_id),
            NodeStoreReaderBackend::Sorted(reader) => reader.get_id(node_id),
        }
    }

    pub fn node_count(&self) -> u64 {
        self.stats().node_count
    }

    pub fn group_count(&self) -> usize {
        self.stats().group_count.unwrap_or(0)
    }

    /// Compatibility statistics for callers that only report sorted stores.
    pub fn sorted_stats(&self) -> Option<(u64, usize)> {
        let stats = self.stats();
        stats.group_count.map(|groups| (stats.node_count, groups))
    }

    /// Return node counts for both backends and group count when available.
    pub fn stats(&self) -> NodeStoreStats {
        match &self.backend {
            NodeStoreReaderBackend::Flat(reader) => NodeStoreStats {
                node_count: reader.node_count,
                group_count: None,
            },
            NodeStoreReaderBackend::Sorted(reader) => NodeStoreStats {
                node_count: reader.node_count(),
                group_count: Some(reader.group_count()),
            },
        }
    }
}

/// Compatibility facade for callers that explicitly build a sorted store.
///
/// Phase12 uses the unified NodeStore, which keeps this backend choice private.
pub struct SortedNodeStore {
    inner: SortedStore,
}

impl Default for SortedNodeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SortedNodeStore {
    pub fn new() -> Self {
        Self {
            inner: SortedStore::new(),
        }
    }

    #[inline]
    pub fn put(&mut self, node_id: i64, lat_e7: i32, lon_e7: i32) -> Result<(), NodeStoreError> {
        self.put_id(NodeId::new(node_id), lat_e7, lon_e7)
    }

    #[inline]
    pub fn put_id(
        &mut self,
        node_id: NodeId,
        lat_e7: i32,
        lon_e7: i32,
    ) -> Result<(), NodeStoreError> {
        self.inner.put_id(node_id, LatLonE7::new(lat_e7, lon_e7))
    }

    #[inline]
    pub fn get(&self, node_id: i64) -> Option<(i32, i32)> {
        self.get_id(NodeId::new(node_id))
    }

    #[inline]
    pub fn get_id(&self, node_id: NodeId) -> Option<(i32, i32)> {
        self.inner.get_id(node_id).map(Into::into)
    }

    pub fn node_count(&self) -> u64 {
        self.inner.node_count()
    }

    pub fn into_reader(self) -> SortedNodeStoreReader {
        NodeStoreReader {
            backend: NodeStoreReaderBackend::Sorted(self.inner.into_reader()),
        }
    }
}

/// Compatibility names now resolve to the unified writer and reader.
pub type NodeIndex = NodeStore;
pub type NodeIndexReader = NodeStoreReader;
pub type SortedNodeStoreReader = NodeStoreReader;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::sorted::SORTED_NODE_ID_LIMIT;
    use super::*;

    #[test]
    fn create_and_get_empty() {
        let dir = crate::SCRATCH.dir(module_path!(), "create_and_get_empty");
        let path = dir.as_path().join("node_index_test.bin");
        let idx = NodeIndex::create(&path).unwrap();
        assert_eq!(idx.get(1), None);
    }

    #[test]
    fn put_and_get() {
        let dir = crate::SCRATCH.dir(module_path!(), "put_and_get");
        let path = dir.as_path().join("node_index_test.bin");
        let mut idx = NodeIndex::create(&path).unwrap();
        idx.put(100, 555_000_000, 133_000_000).unwrap();
        assert_eq!(idx.get(100), Some((555_000_000, 133_000_000)));
    }

    #[test]
    fn put_multiple_get_each() {
        let dir = crate::SCRATCH.dir(module_path!(), "put_multiple_get_each");
        let path = dir.as_path().join("node_index_test.bin");
        let mut idx = NodeIndex::create(&path).unwrap();
        idx.put(10, 100_000, 200_000).unwrap();
        idx.put(20, 300_000, 400_000).unwrap();
        idx.put(30, 500_000, 600_000).unwrap();
        assert_eq!(idx.get(10), Some((100_000, 200_000)));
        assert_eq!(idx.get(20), Some((300_000, 400_000)));
        assert_eq!(idx.get(30), Some((500_000, 600_000)));
    }

    #[test]
    fn get_nonexistent() {
        let dir = crate::SCRATCH.dir(module_path!(), "get_nonexistent");
        let path = dir.as_path().join("node_index_test.bin");
        let mut idx = NodeIndex::create(&path).unwrap();
        idx.put(5, 111, 222).unwrap();
        assert_eq!(idx.get(999), None);
    }

    #[test]
    fn zero_zero_is_valid() {
        // Nodes at lat=0, lon=0 (Gulf of Guinea) should be stored and retrieved correctly.
        let dir = crate::SCRATCH.dir(module_path!(), "zero_zero_is_valid");
        let path = dir.as_path().join("node_index_test.bin");
        let mut idx = NodeIndex::create(&path).unwrap();
        idx.put(1, 0, 0).unwrap();
        assert_eq!(idx.get(1), Some((0, 0)));
    }

    #[test]
    fn overwrite_node() {
        let dir = crate::SCRATCH.dir(module_path!(), "overwrite_node");
        let path = dir.as_path().join("node_index_test.bin");
        let mut idx = NodeIndex::create(&path).unwrap();
        idx.put(42, 111_000, 222_000).unwrap();
        idx.put(42, 333_000, 444_000).unwrap();
        assert_eq!(idx.get(42), Some((333_000, 444_000)));
    }

    #[test]
    fn into_reader() {
        let dir = crate::SCRATCH.dir(module_path!(), "into_reader");
        let path = dir.as_path().join("node_index_test.bin");
        let mut idx = NodeIndex::create(&path).unwrap();
        idx.put(10, 100_000, 200_000).unwrap();
        idx.put(20, 300_000, 400_000).unwrap();

        let reader = idx.into_reader().unwrap();
        assert_eq!(reader.get(10), Some((100_000, 200_000)));
        assert_eq!(reader.get(20), Some((300_000, 400_000)));
        assert_eq!(reader.get(999), None);
    }

    // --- SortedNodeStore tests ---

    #[test]
    fn sorted_create_and_get_empty() {
        let store = SortedNodeStore::new();
        assert_eq!(store.get(1), None);
    }

    #[test]
    fn sorted_put_and_get() {
        let mut store = SortedNodeStore::new();
        store.put(100, 555_000_000, 133_000_000).unwrap();
        assert_eq!(store.get(100), Some((555_000_000, 133_000_000)));
    }

    #[test]
    fn sorted_put_multiple_get_each() {
        let mut store = SortedNodeStore::new();
        store.put(10, 100_000, 200_000).unwrap();
        store.put(20, 300_000, 400_000).unwrap();
        store.put(30, 500_000, 600_000).unwrap();
        assert_eq!(store.get(10), Some((100_000, 200_000)));
        assert_eq!(store.get(20), Some((300_000, 400_000)));
        assert_eq!(store.get(30), Some((500_000, 600_000)));
    }

    #[test]
    fn sorted_get_nonexistent() {
        let mut store = SortedNodeStore::new();
        store.put(5, 111, 222).unwrap();
        assert_eq!(store.get(999), None);
    }

    #[test]
    fn sorted_zero_zero_is_valid() {
        let mut store = SortedNodeStore::new();
        store.put(1, 0, 0).unwrap();
        assert_eq!(store.get(1), Some((0, 0)));
    }

    #[test]
    fn sorted_into_reader() {
        let mut store = SortedNodeStore::new();
        store.put(10, 100_000, 200_000).unwrap();
        store.put(20, 300_000, 400_000).unwrap();
        let reader = store.into_reader();
        assert_eq!(reader.get(10), Some((100_000, 200_000)));
        assert_eq!(reader.get(20), Some((300_000, 400_000)));
        assert_eq!(reader.get(999), None);
    }

    #[test]
    fn sorted_compressed_chunk_spans_distant_longitudes() {
        let mut store = SortedNodeStore::new();
        // Repeated latitudes keep the chunk compressed even with 32-bit
        // longitude offsets. Their span exceeds i32::MAX in E7 units.
        for id in 1..=32 {
            let lon = if id % 2 == 0 {
                1_800_000_000
            } else {
                -1_800_000_000
            };
            store.put(id, 100, lon).unwrap();
        }
        store.put(256, 200, 300).unwrap(); // flush the first chunk for builder reads
        for id in 1..=32 {
            let lon = if id % 2 == 0 {
                1_800_000_000
            } else {
                -1_800_000_000
            };
            assert_eq!(store.get(id), Some((100, lon)));
        }
        let reader = store.into_reader();
        for id in 1..=32 {
            let lon = if id % 2 == 0 {
                1_800_000_000
            } else {
                -1_800_000_000
            };
            assert_eq!(reader.get(id), Some((100, lon)));
        }
    }

    #[test]
    fn sorted_reader_caches_do_not_mix_stores() {
        let mut first = SortedNodeStore::new();
        first.put(10, 100, 200).unwrap();
        let first = first.into_reader();
        let mut second = SortedNodeStore::new();
        second.put(10, 300, 400).unwrap();
        second.put(20, 500, 600).unwrap();
        let second = second.into_reader();

        assert_eq!(first.get(10), Some((100, 200)));
        assert_eq!(second.get(10), Some((300, 400)));
        assert_eq!(second.get(20), Some((500, 600)));
        assert_eq!(first.get(20), None);
        assert_eq!(first.get(10), Some((100, 200)));
    }

    #[test]
    fn sorted_cross_chunk_boundary() {
        let mut store = SortedNodeStore::new();
        store.put(255, 10, 20).unwrap();
        store.put(256, 30, 40).unwrap();
        assert_eq!(store.get(255), Some((10, 20)));
        assert_eq!(store.get(256), Some((30, 40)));
    }

    #[test]
    fn sorted_cross_group_boundary() {
        let mut store = SortedNodeStore::new();
        store.put(65535, 10, 20).unwrap();
        store.put(65536, 30, 40).unwrap();
        let reader = store.into_reader();
        assert_eq!(reader.get(65535), Some((10, 20)));
        assert_eq!(reader.get(65536), Some((30, 40)));
    }

    #[test]
    fn sorted_large_gap_in_ids() {
        let mut store = SortedNodeStore::new();
        store.put(1_000_000, 10, 20).unwrap();
        store.put(10_000_000, 30, 40).unwrap();
        let reader = store.into_reader();
        assert_eq!(reader.get(1_000_000), Some((10, 20)));
        assert_eq!(reader.get(10_000_000), Some((30, 40)));
        assert_eq!(reader.get(5_000_000), None);
    }

    #[test]
    fn sorted_single_node() {
        let mut store = SortedNodeStore::new();
        store.put(42, 100, 200).unwrap();
        let reader = store.into_reader();
        assert_eq!(reader.get(42), Some((100, 200)));
        assert_eq!(reader.get(41), None);
        assert_eq!(reader.get(43), None);
    }

    #[test]
    fn sorted_dense_chunk() {
        let mut store = SortedNodeStore::new();
        for i in 0..256i64 {
            #[allow(clippy::cast_possible_truncation)]
            store.put(i, i as i32 * 100, i as i32 * 200).unwrap();
        }
        let reader = store.into_reader();
        for i in 0..256i64 {
            #[allow(clippy::cast_possible_truncation)]
            {
                assert_eq!(reader.get(i), Some((i as i32 * 100, i as i32 * 200)));
            }
        }
    }

    #[test]
    fn sorted_empty_into_reader() {
        let store = SortedNodeStore::new();
        let reader = store.into_reader();
        assert_eq!(reader.get(0), None);
        assert_eq!(reader.get(1_000_000), None);
    }

    #[test]
    fn sorted_high_node_id() {
        let mut store = SortedNodeStore::new();
        store.put(12_000_000_000, 550_000_000, 130_000_000).unwrap();
        let reader = store.into_reader();
        assert_eq!(reader.get(12_000_000_000), Some((550_000_000, 130_000_000)));
    }

    #[test]
    fn sorted_refuses_ids_past_its_dense_directory_range() {
        let mut store = SortedNodeStore::new();
        let limit = i64::try_from(SORTED_NODE_ID_LIMIT).unwrap();
        let err = store.put(limit, 1, 1).unwrap_err();
        assert!(matches!(err, NodeStoreError::IdCap { node_id, .. } if node_id == limit));
        assert!(err.is_input_rejection());
        // The refusal left no state behind: the ID below the limit stores.
        store.put(limit - 1, 1, 1).unwrap();
        assert_eq!(store.into_reader().get(limit - 1), Some((1, 1)));
    }

    #[test]
    fn sorted_rejects_non_monotonic() {
        let mut store = SortedNodeStore::new();
        store.put(10, 100, 200).unwrap();
        let err = store.put(5, 300, 400).unwrap_err();
        assert!(matches!(
            err,
            NodeStoreError::NotIncreasing {
                node_id: 5,
                previous: 10
            }
        ));
        assert!(err.is_input_rejection());
    }

    #[test]
    fn sorted_rejects_duplicate_id() {
        let mut store = SortedNodeStore::new();
        store.put(10, 100, 200).unwrap();
        let err = store.put(10, 300, 400).unwrap_err();
        assert!(matches!(
            err,
            NodeStoreError::NotIncreasing { node_id: 10, .. }
        ));
    }

    #[test]
    fn both_backends_reject_negative_ids() {
        let mut sorted = NodeStore::new_sorted();
        assert!(matches!(
            sorted.put(-1, 0, 0),
            Err(NodeStoreError::NegativeId { node_id: -1 })
        ));
        let dir = crate::SCRATCH.dir(module_path!(), "both_backends_reject_negative_ids");
        let mut flat = NodeStore::create_flat(&dir.as_path().join("neg.bin")).unwrap();
        assert!(matches!(
            flat.put(-1, 0, 0),
            Err(NodeStoreError::NegativeId { node_id: -1 })
        ));
    }

    #[test]
    fn unbounded_flat_rejects_unaddressable_ids() {
        let dir = crate::SCRATCH.dir(module_path!(), "unbounded_flat_rejects_unaddressable_ids");
        let mut flat = NodeStore::create_flat_unbounded(&dir.as_path().join("big.bin")).unwrap();
        let err = flat.put(i64::MAX, 1, 1).unwrap_err();
        assert!(matches!(
            err,
            NodeStoreError::OffsetOverflow { node_id: i64::MAX }
        ));
        assert!(err.is_input_rejection());
    }

    #[test]
    fn grow_failures_keep_their_io_cause() {
        let err = NodeStoreError::Grow(io::Error::from_raw_os_error(28));
        assert!(!err.is_input_rejection());
        let source = std::error::Error::source(&err)
            .and_then(|e| e.downcast_ref::<io::Error>())
            .unwrap();
        assert_eq!(source.raw_os_error(), Some(28));
    }

    #[test]
    fn node_store_sorted_variant() {
        let mut store = NodeStore::new_sorted();
        store
            .put_coord_id(NodeId::new(100), LatLonE7::new(555_000_000, 133_000_000))
            .unwrap();
        let reader = store.into_reader().unwrap();
        assert_eq!(
            reader.get_coord_id(NodeId::new(100)),
            Some(LatLonE7::new(555_000_000, 133_000_000))
        );
        assert_eq!(reader.get(999), None);
    }

    #[test]
    fn node_store_flat_variant() {
        let dir = crate::SCRATCH.dir(module_path!(), "node_store_flat_variant");
        let path = dir.as_path().join("node_index_test.bin");
        let mut store = NodeStore::create_flat(&path).unwrap();
        store.put(100, 555_000_000, 133_000_000).unwrap();
        let reader = store.into_reader().unwrap();
        assert_eq!(reader.get(100), Some((555_000_000, 133_000_000)));
        assert_eq!(reader.get(999), None);
    }

    #[test]
    fn flat_index_safety_cap_triggers() {
        let dir = crate::SCRATCH.dir(module_path!(), "flat_index_safety_cap_triggers");
        let path = dir.as_path().join("node_index_cap.bin");
        let mut idx = NodeIndex::create(&path).unwrap();
        #[allow(clippy::cast_possible_wrap)]
        let node_id = ((MAX_FLAT_INDEX_SIZE / ENTRY_SIZE) + 1) as i64;
        let err = idx.put(node_id, 1, 1).unwrap_err();
        assert!(matches!(
            err,
            NodeStoreError::SafetyCap { node_id: id, cap_bytes: MAX_FLAT_INDEX_SIZE, .. }
                if id == node_id
        ));
        assert!(err.is_input_rejection());
        assert!(
            err.to_string()
                .contains("flat node index safety cap exceeded")
        );
    }
}
