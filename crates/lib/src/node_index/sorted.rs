//! The compact sorted node store: 64K-id groups of 256-id chunks, each chunk
//! a presence mask over its ids and FOR-bitpacked latitude and longitude
//! offsets.
//!
//! Construction is split so no single owner has to touch every node. A
//! [`SegmentBuilder`] turns one run of strictly increasing ids (a node block)
//! into a [`Segment`]: chunks wholly inside the run are encoded by the
//! builder, while its first and last chunk stay raw because a neighbouring
//! run may continue them. [`SortedStore::apply`] takes segments in file
//! order, checks the seam between runs, merges raw fragments into one open
//! chunk and appends encoded chunks to their group, so its work follows
//! chunks, not nodes. Sequential [`SortedStore::put_id`] is the same open
//! chunk fed one node at a time.
//!
//! Lookups read one coordinate straight out of the packed chunk: rank in the
//! group's chunk mask, a per-group offset table to the chunk, rank in the
//! chunk's node mask, and one bit-extract per axis. An earlier reader
//! decoded the whole chunk (up to 256 pairs) into an eight-slot thread-local
//! cache per lookup miss and reached the chunk by a linear scan of the group
//! blob; on raw denmark (hotpath 24360f2c) about a quarter of the lookups
//! missed, and the decode and the scan took 5.97 s and 3.22 s of summed CPU.

use super::{LatLonE7, NodeId, NodeStoreError};

// Tried NODES_PER_CHUNK = 512 (halving chunk count to reduce decompress_chunk calls).
// Result: 6.5% fewer decompress calls but each 2x slower (decompressing 512 vs 256 nodes),
// blob grew 270→294 MB increasing DRAM pressure. Net PBF phase +800ms regression. Reverted.
// That measurement predates single-pair extraction, which no longer decodes a chunk.
pub(super) const NODES_PER_CHUNK: usize = 256;
pub(super) const NODES_PER_GROUP: u64 = 256 * 256; // 65536
const CHUNKS_PER_GROUP: u64 = NODES_PER_GROUP / NODES_PER_CHUNK as u64;

/// Exclusive upper bound on sorted-store node IDs. The group directory is a
/// dense `Vec<Option<Box<Group>>>` indexed by `id / NODES_PER_GROUP`, so its
/// length follows the largest ID, not the node count: one huge ID in a tiny
/// file would otherwise allocate proportionally or abort. 2^40 caps the
/// directory at 2^24 slots, a 128 MiB request on 64-bit targets, while
/// sitting about two orders of magnitude above the OSM node ID range
/// (around 2^34 in 2026). Dense indexing keeps the reader's lookup, the
/// way-resolution hot path, a single index.
pub(super) const SORTED_NODE_ID_LIMIT: u64 = 1 << 40;
const BITMASK_BYTES: usize = 32; // 256 bits

/// Set bit `pos` (0..255) in a 256-bit mask.
#[inline]
fn set_bit(mask: &mut [u8; BITMASK_BYTES], pos: u8) {
    mask[pos as usize / 8] |= 1 << (pos % 8);
}

/// Test whether bit `pos` (0..255) is set in a 256-bit mask.
#[inline]
fn test_bit(mask: &[u8; BITMASK_BYTES], pos: u8) -> bool {
    mask[pos as usize / 8] & (1 << (pos % 8)) != 0
}

/// Count set bits before position `pos` in a 256-bit mask.
/// This gives the index into the packed array for the element at `pos`.
///
/// Word-wise: bit `p` lives at byte `p / 8`, bit `p % 8`, which is bit
/// `p % 64` of the little-endian u64 at word `p / 64` on any host, so the
/// rank is the popcount of the whole words below plus the masked partial
/// word - at most four popcounts instead of up to 32.
#[inline]
#[allow(clippy::unwrap_used)]
fn count_bits_before(mask: &[u8; BITMASK_BYTES], pos: u8) -> usize {
    let word = |w: usize| u64::from_le_bytes(mask[w * 8..w * 8 + 8].try_into().unwrap());
    let word_idx = pos as usize / 64;
    let mut total = 0u32;
    for w in 0..word_idx {
        total += word(w).count_ones();
    }
    total += (word(word_idx) & ((1u64 << (pos % 64)) - 1)).count_ones();
    total as usize
}

/// Count total set bits in a 256-bit mask.
#[inline]
fn count_set_bits(mask: &[u8; BITMASK_BYTES]) -> usize {
    let (words, _) = mask.as_chunks::<8>();
    words
        .iter()
        .map(|w| u64::from_le_bytes(*w).count_ones() as usize)
        .sum()
}

// ---------------------------------------------------------------------------
// Exact-size FOR bitpacking: N values at a given bit width, no padding to
// block boundaries, read back one value at a time.
// ---------------------------------------------------------------------------

mod codec {
    use super::LatLonE7;

    /// Pack `values` at `bit_width` bits each, appending to `dest`.
    /// Output size: ceiling of values.len() * bit_width / 8 bytes.
    #[allow(clippy::cast_possible_truncation)]
    fn bitpack_values_into(values: &[u32], bit_width: u8, dest: &mut Vec<u8>) {
        if bit_width == 0 {
            return;
        }
        let bw = u32::from(bit_width);
        let mask = if bw >= 32 { u64::MAX } else { (1u64 << bw) - 1 };
        let mut accumulator: u64 = 0;
        let mut bits_in_acc: u32 = 0;
        for &v in values {
            accumulator |= (u64::from(v) & mask) << bits_in_acc;
            bits_in_acc += bw;
            while bits_in_acc >= 8 {
                dest.push(accumulator as u8);
                accumulator >>= 8;
                bits_in_acc -= 8;
            }
        }
        if bits_in_acc > 0 {
            dest.push(accumulator as u8);
        }
    }

    /// Compute the minimum number of bits needed to represent the max value.
    fn required_bits(max_val: u32) -> u8 {
        if max_val == 0 {
            return 0;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            (32 - max_val.leading_zeros()) as u8
        }
    }

    /// Compress coordinates with exact-size FOR and append to `dest`.
    /// Format: [lat_min:4][lon_min:4][lat_bits:1][lon_bits:1][packed lat][packed lon]
    #[allow(clippy::cast_possible_truncation)]
    pub(super) fn compress_coords_into(
        coords: &[LatLonE7],
        lat_offsets: &mut Vec<u32>,
        lon_offsets: &mut Vec<u32>,
        dest: &mut Vec<u8>,
    ) {
        let lat_min = coords.iter().map(|coord| coord.lat).min().unwrap_or(0);
        let lon_min = coords.iter().map(|coord| coord.lon).min().unwrap_or(0);

        // Offsets are unsigned and can span the full i32 coordinate range.
        // Use modular arithmetic for the intermediate signed representation.
        lat_offsets.clear();
        lon_offsets.clear();
        #[allow(clippy::cast_sign_loss)]
        for coord in coords {
            lat_offsets.push(coord.lat.wrapping_sub(lat_min) as u32);
            lon_offsets.push(coord.lon.wrapping_sub(lon_min) as u32);
        }
        let lat_bits = required_bits(lat_offsets.iter().copied().max().unwrap_or(0));
        let lon_bits = required_bits(lon_offsets.iter().copied().max().unwrap_or(0));

        dest.extend_from_slice(&lat_min.to_le_bytes());
        dest.extend_from_slice(&lon_min.to_le_bytes());
        dest.push(lat_bits);
        dest.push(lon_bits);
        bitpack_values_into(lat_offsets, lat_bits, dest);
        bitpack_values_into(lon_offsets, lon_bits, dest);
    }

    /// Eight little-endian bytes of `bytes` from `at`, zero past its end.
    #[inline]
    #[allow(clippy::unwrap_used)]
    fn read_u64_le(bytes: &[u8], at: usize) -> u64 {
        if let Some(window) = bytes.get(at..at + 8) {
            return u64::from_le_bytes(window.try_into().unwrap());
        }
        let tail = bytes.get(at..).unwrap_or(&[]);
        let mut buf = [0u8; 8];
        buf[..tail.len()].copy_from_slice(tail);
        u64::from_le_bytes(buf)
    }

    /// Value `index` of a stream packed at `bit_width` bits. A value spans at
    /// most 32 bits from a bit offset below 8, so one 64-bit window holds it;
    /// the window is bounded by the stream, so the last value of the last
    /// stream in a buffer reads no byte past it.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn unpack_at(stream: &[u8], index: usize, bit_width: u8) -> u32 {
        if bit_width == 0 {
            return 0;
        }
        let bit = index * bit_width as usize;
        let mask = (1u64 << bit_width) - 1;
        ((read_u64_le(stream, bit / 8) >> (bit % 8)) & mask) as u32
    }

    /// Coordinate `rank` of a chunk payload holding `n` pairs, compressed
    /// (the format above) or raw (sequential little-endian `(i32, i32)`).
    #[inline]
    #[allow(clippy::unwrap_used, clippy::cast_possible_wrap)]
    pub(super) fn coord_at(n: usize, compressed: bool, packed: &[u8], rank: usize) -> LatLonE7 {
        let i32_at = |at: usize| i32::from_le_bytes(packed[at..at + 4].try_into().unwrap());
        if !compressed {
            return LatLonE7::new(i32_at(rank * 8), i32_at(rank * 8 + 4));
        }
        let (lat_bits, lon_bits) = (packed[8], packed[9]);
        let lat_len = (n * lat_bits as usize).div_ceil(8);
        let lat_stream = &packed[10..10 + lat_len];
        let lon_stream = &packed[10 + lat_len..];
        LatLonE7::new(
            i32_at(0).wrapping_add(unpack_at(lat_stream, rank, lat_bits) as i32),
            i32_at(4).wrapping_add(unpack_at(lon_stream, rank, lon_bits) as i32),
        )
    }
}

use self::codec::{compress_coords_into, coord_at};

/// Chunk record layout: `[node_mask: 32][flags_and_len: u16][payload]`,
/// where flags_and_len bit 15 = compressed and bits 0-14 = payload length.
const CHUNK_HEADER_SIZE: usize = BITMASK_BYTES + 2;

/// The coordinate of `node_in_chunk` in the chunk record starting `record`.
#[inline]
#[allow(clippy::unwrap_used)]
fn chunk_coord(record: &[u8], node_in_chunk: u8) -> Option<LatLonE7> {
    let node_mask: &[u8; BITMASK_BYTES] = record[..BITMASK_BYTES].try_into().unwrap();
    if !test_bit(node_mask, node_in_chunk) {
        return None;
    }
    let fl = u16::from_le_bytes([record[BITMASK_BYTES], record[BITMASK_BYTES + 1]]);
    let len = (fl & 0x7FFF) as usize;
    let payload = &record[CHUNK_HEADER_SIZE..CHUNK_HEADER_SIZE + len];
    Some(coord_at(
        count_set_bits(node_mask),
        fl & 0x8000 != 0,
        payload,
        count_bits_before(node_mask, node_in_chunk),
    ))
}

/// The coordinate of one node in a group: present-chunk rank, the chunk's
/// offset, then the chunk record.
#[inline]
fn group_coord(
    chunk_mask: &[u8; BITMASK_BYTES],
    offsets: &[u32],
    data: &[u8],
    chunk_id: u8,
    node_in_chunk: u8,
) -> Option<LatLonE7> {
    if !test_bit(chunk_mask, chunk_id) {
        return None;
    }
    let offset = offsets[count_bits_before(chunk_mask, chunk_id)] as usize;
    chunk_coord(&data[offset..], node_in_chunk)
}

/// The group, chunk-in-group and node-in-chunk positions of an id.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn split_id(id: u64) -> (u64, u8, u8) {
    (
        id / NODES_PER_GROUP,
        ((id / NODES_PER_CHUNK as u64) % CHUNKS_PER_GROUP) as u8,
        (id % NODES_PER_CHUNK as u64) as u8,
    )
}

/// The store's id contract, checked in this order: non-negative, strictly
/// above `previous`, below [`SORTED_NODE_ID_LIMIT`].
fn admit(node_id: NodeId, previous: Option<NodeId>) -> Result<u64, NodeStoreError> {
    let id = node_id
        .as_nonnegative_u64()
        .ok_or(NodeStoreError::NegativeId {
            node_id: node_id.as_i64(),
        })?;
    if let Some(previous) = previous
        && node_id <= previous
    {
        return Err(NodeStoreError::NotIncreasing {
            node_id: node_id.as_i64(),
            previous: previous.as_i64(),
        });
    }
    if id >= SORTED_NODE_ID_LIMIT {
        return Err(NodeStoreError::IdCap {
            node_id: node_id.as_i64(),
            limit: SORTED_NODE_ID_LIMIT,
        });
    }
    Ok(id)
}

/// Raw coordinates of one 256-id chunk, in id order.
struct OpenChunk {
    /// Global chunk number, `id / NODES_PER_CHUNK`.
    chunk: u64,
    mask: [u8; BITMASK_BYTES],
    coords: Vec<LatLonE7>,
}

impl OpenChunk {
    fn new(chunk: u64, mut coords: Vec<LatLonE7>) -> Self {
        coords.clear();
        Self {
            chunk,
            mask: [0; BITMASK_BYTES],
            coords,
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn push(&mut self, id: u64, coord: LatLonE7) {
        set_bit(&mut self.mask, (id % NODES_PER_CHUNK as u64) as u8);
        self.coords.push(coord);
    }

    /// Append a later fragment of the same chunk. Every id in it is above
    /// every id here, so the masks are disjoint and rank order is append order.
    fn absorb(&mut self, later: &OpenChunk) {
        for (mine, theirs) in self.mask.iter_mut().zip(later.mask) {
            *mine |= theirs;
        }
        self.coords.extend_from_slice(&later.coords);
    }

    #[allow(clippy::cast_possible_truncation)]
    fn coord(&self, node_in_chunk: u8) -> Option<LatLonE7> {
        test_bit(&self.mask, node_in_chunk)
            .then(|| self.coords[count_bits_before(&self.mask, node_in_chunk)])
    }
}

/// Scratch for encoding chunk records, reused across chunks.
#[derive(Default)]
struct ChunkEncoder {
    packed: Vec<u8>,
    lat: Vec<u32>,
    lon: Vec<u32>,
}

impl ChunkEncoder {
    /// Append `chunk`'s record to `dest`, FOR-compressed unless that would
    /// be larger than the raw pairs.
    fn encode(&mut self, chunk: &OpenChunk, dest: &mut Vec<u8>) {
        self.packed.clear();
        compress_coords_into(
            &chunk.coords,
            &mut self.lat,
            &mut self.lon,
            &mut self.packed,
        );
        let raw_size = chunk.coords.len() * 8;
        dest.extend_from_slice(&chunk.mask);
        if self.packed.len() < raw_size {
            dest.extend_from_slice(&encode_flags_and_len(true, self.packed.len()).to_le_bytes());
            dest.extend_from_slice(&self.packed);
        } else {
            dest.extend_from_slice(&encode_flags_and_len(false, raw_size).to_le_bytes());
            for coord in &chunk.coords {
                dest.extend_from_slice(&coord.lat.to_le_bytes());
                dest.extend_from_slice(&coord.lon.to_le_bytes());
            }
        }
    }
}

/// Encode flags_and_len: bit 15 = compressed, bits 0-14 = payload length.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn encode_flags_and_len(compressed: bool, packed_len: usize) -> u16 {
    debug_assert!(
        packed_len <= 0x7FFF,
        "packed_len {packed_len} exceeds 15-bit limit"
    );
    let flags = if compressed { 0x8000u16 } else { 0u16 };
    flags | packed_len as u16
}

enum SegmentChunk {
    /// The run's first or last chunk, which a neighbouring run may continue.
    Open(OpenChunk),
    /// A chunk wholly inside the run: its encoded record in `Segment::bytes`.
    Sealed {
        chunk: u64,
        start: usize,
        end: usize,
    },
}

/// One run of strictly increasing node ids, ready to apply in file order.
#[derive(Default)]
pub(super) struct Segment {
    /// The run's first id, once it passed the non-negative check: the seam
    /// against the previous run is checked on it even when the run failed
    /// later, because the store checks order before the id cap and before
    /// the caller reads the node's tags.
    first_id: Option<NodeId>,
    last_id: Option<NodeId>,
    node_count: u64,
    chunks: Vec<SegmentChunk>,
    bytes: Vec<u8>,
}

/// Builds a [`Segment`] off the store's owner. Reusable: [`Self::take`]
/// leaves it empty with its scratch.
#[derive(Default)]
pub(super) struct SegmentBuilder {
    segment: Segment,
    open: Option<OpenChunk>,
    spare: Vec<LatLonE7>,
    encoder: ChunkEncoder,
}

impl SegmentBuilder {
    /// Add the next node of the run. After an error the run ends: the
    /// caller stops pushing and applies what was built.
    pub(super) fn push(&mut self, node_id: NodeId, coord: LatLonE7) -> Result<(), NodeStoreError> {
        if self.segment.first_id.is_none() && node_id.as_i64() >= 0 {
            self.segment.first_id = Some(node_id);
        }
        let id = admit(node_id, self.segment.last_id)?;
        self.segment.last_id = Some(node_id);
        self.segment.node_count += 1;
        let chunk = id / NODES_PER_CHUNK as u64;
        match self.open.as_mut() {
            Some(open) if open.chunk == chunk => open.push(id, coord),
            _ => {
                if let Some(closed) = self.open.take() {
                    self.close(closed);
                }
                let mut open = OpenChunk::new(chunk, std::mem::take(&mut self.spare));
                open.push(id, coord);
                self.open = Some(open);
            }
        }
        Ok(())
    }

    /// The run's first chunk stays raw; later ones are wholly inside it.
    fn close(&mut self, chunk: OpenChunk) {
        if self.segment.chunks.is_empty() {
            self.segment.chunks.push(SegmentChunk::Open(chunk));
            return;
        }
        let start = self.segment.bytes.len();
        self.encoder.encode(&chunk, &mut self.segment.bytes);
        self.segment.chunks.push(SegmentChunk::Sealed {
            chunk: chunk.chunk,
            start,
            end: self.segment.bytes.len(),
        });
        self.spare = chunk.coords;
    }

    /// The finished segment; the run's last chunk stays raw.
    pub(super) fn take(&mut self) -> Segment {
        if let Some(last) = self.open.take() {
            self.segment.chunks.push(SegmentChunk::Open(last));
        }
        std::mem::take(&mut self.segment)
    }
}

/// A finalized group: which of its 256 chunks are present, each present
/// chunk's record offset in `data`, and the records.
struct Group {
    chunk_mask: [u8; BITMASK_BYTES],
    offsets: Box<[u32]>,
    data: Box<[u8]>,
}

/// The group receiving records.
struct GroupBuilder {
    group_id: u64,
    chunk_mask: [u8; BITMASK_BYTES],
    offsets: Vec<u32>,
    data: Vec<u8>,
}

/// The writable sorted store: applies segments in file order, or takes
/// nodes one at a time.
pub(super) struct SortedStore {
    /// Completed groups, indexed by group_id. None = no nodes in that group.
    groups: Vec<Option<Box<Group>>>,
    building: Option<GroupBuilder>,
    /// The highest chunk seen, still raw: the next run or put may continue it.
    pending: Option<OpenChunk>,
    last_id: Option<NodeId>,
    node_count: u64,
    encoder: ChunkEncoder,
    record: Vec<u8>,
}

impl SortedStore {
    pub(super) fn new() -> Self {
        Self {
            groups: Vec::new(),
            building: None,
            pending: None,
            last_id: None,
            node_count: 0,
            encoder: ChunkEncoder::default(),
            record: Vec::new(),
        }
    }

    /// Store one node. Node IDs MUST be strictly increasing.
    pub(super) fn put_id(
        &mut self,
        node_id: NodeId,
        coord: LatLonE7,
    ) -> Result<(), NodeStoreError> {
        let id = admit(node_id, self.last_id)?;
        self.last_id = Some(node_id);
        self.node_count += 1;
        let chunk = id / NODES_PER_CHUNK as u64;
        if self.pending.as_ref().is_none_or(|p| p.chunk != chunk) {
            let spare = self.close_pending().unwrap_or_default();
            self.pending = Some(OpenChunk::new(chunk, spare));
        }
        if let Some(pending) = self.pending.as_mut() {
            pending.push(id, coord);
        }
        Ok(())
    }

    /// Apply the next run in file order. The seam is checked first, so a
    /// run that starts at or below the previous run's last id is refused
    /// whatever else went wrong in it; otherwise every node the run accepted
    /// is stored.
    pub(super) fn apply(&mut self, segment: Segment) -> Result<(), NodeStoreError> {
        if let (Some(first), Some(previous)) = (segment.first_id, self.last_id)
            && first <= previous
        {
            return Err(NodeStoreError::NotIncreasing {
                node_id: first.as_i64(),
                previous: previous.as_i64(),
            });
        }
        for chunk in segment.chunks {
            match chunk {
                SegmentChunk::Open(fragment) => match self.pending.as_mut() {
                    Some(pending) if pending.chunk == fragment.chunk => pending.absorb(&fragment),
                    _ => {
                        self.close_pending();
                        self.pending = Some(fragment);
                    }
                },
                SegmentChunk::Sealed { chunk, start, end } => {
                    self.close_pending();
                    self.append_record(chunk, &segment.bytes[start..end]);
                }
            }
        }
        if segment.last_id.is_some() {
            self.last_id = segment.last_id;
        }
        self.node_count += segment.node_count;
        Ok(())
    }

    /// Encode and append the pending chunk; hands back its coordinate
    /// buffer for reuse.
    fn close_pending(&mut self) -> Option<Vec<LatLonE7>> {
        let pending = self.pending.take()?;
        let mut record = std::mem::take(&mut self.record);
        record.clear();
        self.encoder.encode(&pending, &mut record);
        self.append_record(pending.chunk, &record);
        self.record = record;
        Some(pending.coords)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn append_record(&mut self, chunk: u64, record: &[u8]) {
        let group_id = chunk / CHUNKS_PER_GROUP;
        if self
            .building
            .as_ref()
            .is_none_or(|b| b.group_id != group_id)
        {
            self.close_group();
            self.grow_groups(group_id as usize);
            self.building = Some(GroupBuilder {
                group_id,
                chunk_mask: [0; BITMASK_BYTES],
                offsets: Vec::new(),
                data: Vec::new(),
            });
        }
        if let Some(building) = self.building.as_mut() {
            set_bit(&mut building.chunk_mask, (chunk % CHUNKS_PER_GROUP) as u8);
            // A group holds at most 256 records of at most 34 + 2048 bytes.
            building.offsets.push(building.data.len() as u32);
            building.data.extend_from_slice(record);
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn close_group(&mut self) {
        let Some(building) = self.building.take() else {
            return;
        };
        self.groups[building.group_id as usize] = Some(Box::new(Group {
            chunk_mask: building.chunk_mask,
            offsets: building.offsets.into_boxed_slice(),
            data: building.data.into_boxed_slice(),
        }));
    }

    /// Extend the directory to hold `group_id`. Growth stays geometric, so a
    /// sorted file adding one group at a time does not reallocate per group,
    /// but the request is clamped at the slot count `SORTED_NODE_ID_LIMIT`
    /// allows rather than doubling past it.
    #[allow(clippy::cast_possible_truncation)]
    fn grow_groups(&mut self, group_id: usize) {
        const MAX_SLOTS: usize = (SORTED_NODE_ID_LIMIT / NODES_PER_GROUP) as usize;
        let target = group_id + 1;
        let len = self.groups.len();
        if len < target {
            if self.groups.capacity() < target {
                let wanted = target.max(self.groups.capacity().saturating_mul(2).min(MAX_SLOTS));
                self.groups.reserve_exact(wanted - len);
            }
            self.groups.resize_with(target, || None);
        }
    }

    /// Read back while building (tests and the compatibility facade).
    #[allow(clippy::cast_possible_truncation)]
    pub(super) fn get_id(&self, node_id: NodeId) -> Option<LatLonE7> {
        let id = node_id.as_nonnegative_u64()?;
        let (group_id, chunk_id, node_in_chunk) = split_id(id);
        if let Some(pending) = self.pending.as_ref()
            && pending.chunk == id / NODES_PER_CHUNK as u64
        {
            return pending.coord(node_in_chunk);
        }
        if let Some(b) = self.building.as_ref()
            && b.group_id == group_id
        {
            return group_coord(&b.chunk_mask, &b.offsets, &b.data, chunk_id, node_in_chunk);
        }
        let group = self.groups.get(group_id as usize)?.as_ref()?;
        group_coord(
            &group.chunk_mask,
            &group.offsets,
            &group.data,
            chunk_id,
            node_in_chunk,
        )
    }

    pub(super) fn node_count(&self) -> u64 {
        self.node_count
    }

    /// Convert to a read-only reader. Consumes the store.
    ///
    /// An ELIVAGAR_NODE_STATS scan used to live here: it walked every group
    /// blob to report chunk counts, compression ratio and blob bytes. Deleted
    /// 2026-07-15: it charged raw-path runs inside phase12_ms, and the
    /// always-on node_store_nodes / node_store_groups counters carry the
    /// ledger need to the sidecar.
    pub(super) fn into_reader(mut self) -> SortedReader {
        self.close_pending();
        self.close_group();
        SortedReader {
            group_count: self.groups.len(),
            groups: self.groups,
            node_count: self.node_count,
        }
    }
}

/// Read-only sorted node coordinate store. Safe for concurrent reads from
/// rayon threads: all data is immutable and lookups keep no state.
pub(super) struct SortedReader {
    groups: Vec<Option<Box<Group>>>,
    node_count: u64,
    group_count: usize,
}

impl SortedReader {
    pub(super) fn node_count(&self) -> u64 {
        self.node_count
    }

    pub(super) fn group_count(&self) -> usize {
        self.group_count
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(super) fn get_id(&self, node_id: NodeId) -> Option<LatLonE7> {
        let (group_id, chunk_id, node_in_chunk) = split_id(node_id.as_nonnegative_u64()?);
        let group = self.groups.get(group_id as usize)?.as_ref()?;
        group_coord(
            &group.chunk_mask,
            &group.offsets,
            &group.data,
            chunk_id,
            node_in_chunk,
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn bitmask_set_and_test() {
        let mut mask = [0u8; BITMASK_BYTES];
        assert!(!test_bit(&mask, 0));
        set_bit(&mut mask, 0);
        assert!(test_bit(&mask, 0));
        assert!(!test_bit(&mask, 1));

        set_bit(&mut mask, 255);
        assert!(test_bit(&mask, 255));
        assert!(!test_bit(&mask, 254));
    }

    #[test]
    fn bitmask_count_before() {
        let mut mask = [0u8; BITMASK_BYTES];
        set_bit(&mut mask, 3);
        set_bit(&mut mask, 7);
        set_bit(&mut mask, 10);
        assert_eq!(count_bits_before(&mask, 3), 0);
        assert_eq!(count_bits_before(&mask, 7), 1);
        assert_eq!(count_bits_before(&mask, 10), 2);
        assert_eq!(count_bits_before(&mask, 200), 3);
        assert_eq!(count_set_bits(&mask), 3);
    }

    #[test]
    fn bitmask_count_before_dense() {
        let mask = [0xFF_u8; BITMASK_BYTES];
        assert_eq!(count_bits_before(&mask, 0), 0);
        assert_eq!(count_bits_before(&mask, 128), 128);
        assert_eq!(count_bits_before(&mask, 255), 255);
        assert_eq!(count_set_bits(&mask), 256);
    }

    #[test]
    fn bitmask_count_before_matches_bytewise_rank() {
        let mut state = 0x1234_5678_9ABC_DEF0_u64;
        for _ in 0..64 {
            let mut mask = [0u8; BITMASK_BYTES];
            for b in &mut mask {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                *b = state.to_le_bytes()[7];
            }
            let mut expected = 0usize;
            for pos in 0..=255u8 {
                assert_eq!(count_bits_before(&mask, pos), expected, "pos {pos}");
                if test_bit(&mask, pos) {
                    expected += 1;
                }
            }
        }
    }

    fn next_i32(state: &mut u64) -> i32 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = *state;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let bytes = (value ^ (value >> 31)).to_le_bytes();
        i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    #[test]
    fn for_codec_round_trips_full_i32_range_at_every_chunk_length() {
        let mut state = 0x7A31_19D4_C2E5_806B;
        for n in 1..=NODES_PER_CHUNK {
            let mut lats = (0..n).map(|_| next_i32(&mut state)).collect::<Vec<_>>();
            let mut lons = (0..n).map(|_| next_i32(&mut state)).collect::<Vec<_>>();
            if n >= 2 {
                lats[0] = i32::MIN;
                lats[n - 1] = i32::MAX;
                lons[0] = i32::MAX;
                lons[n - 1] = i32::MIN;
            }
            let coords = lats
                .iter()
                .copied()
                .zip(lons.iter().copied())
                .map(LatLonE7::from)
                .collect::<Vec<_>>();

            let mut lat_offsets = Vec::with_capacity(n);
            let mut lon_offsets = Vec::with_capacity(n);
            let mut packed = Vec::new();
            compress_coords_into(&coords, &mut lat_offsets, &mut lon_offsets, &mut packed);

            if n >= 2 {
                assert_eq!(packed[8], 32, "latitude width at chunk length {n}");
                assert_eq!(packed[9], 32, "longitude width at chunk length {n}");
            }
            // The payload is the exact allocation, so the last value of the
            // longitude stream exercises the bounded read.
            let packed = packed.into_boxed_slice();
            for (rank, want) in coords.iter().enumerate() {
                assert_eq!(coord_at(n, true, &packed, rank), *want, "n {n} rank {rank}");
            }
        }
    }

    #[test]
    fn for_codec_extracts_at_every_width() {
        let mut state = 0x0123_4567_89AB_CDEF;
        for bits in 0..=31u32 {
            let span = if bits == 0 { 0 } else { (1i64 << bits) - 1 };
            for n in [1usize, 2, 7, 8, 9, 63, 255, 256] {
                let coords = (0..n)
                    .map(|i| {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let pick = |s: &mut u64| {
                            let r = i64::from(next_i32(s).unsigned_abs());
                            if span == 0 {
                                0
                            } else {
                                (r % (span + 1)) as i32
                            }
                        };
                        let (mut lat, mut lon) = (pick(&mut state), pick(&mut state));
                        #[allow(clippy::cast_possible_truncation)]
                        if i == 0 && span > 0 {
                            lat = span as i32;
                            lon = span as i32;
                        }
                        LatLonE7::new(
                            lat.wrapping_sub(900_000_000),
                            lon.wrapping_sub(1_800_000_000),
                        )
                    })
                    .collect::<Vec<_>>();
                let (mut a, mut b, mut packed) = (Vec::new(), Vec::new(), Vec::new());
                compress_coords_into(&coords, &mut a, &mut b, &mut packed);
                let packed = packed.into_boxed_slice();
                for (rank, want) in coords.iter().enumerate() {
                    assert_eq!(coord_at(n, true, &packed, rank), *want, "bits {bits} n {n}");
                }
            }
        }
    }

    /// Ids and coordinates of a sorted node stream with dense runs, gaps
    /// inside chunks and across groups.
    fn stream() -> Vec<(i64, LatLonE7)> {
        let mut state = 0x5EED_u64;
        let mut out = Vec::new();
        let mut id = 3i64;
        while out.len() < 40_000 {
            let step = match next_i32(&mut state).rem_euclid(100) {
                0 => 70_000,
                1..=5 => 300,
                6..=30 => 2,
                _ => 1,
            };
            id += step;
            let lat = 550_000_000 + next_i32(&mut state).rem_euclid(1_000_000);
            let lon = 100_000_000 + next_i32(&mut state).rem_euclid(1_000_000);
            out.push((id, LatLonE7::new(lat, lon)));
        }
        out
    }

    #[test]
    fn segments_cut_anywhere_build_the_sequential_store() {
        let nodes = stream();
        let mut sequential = SortedStore::new();
        for &(id, coord) in &nodes {
            sequential.put_id(NodeId::new(id), coord).unwrap();
        }
        let sequential = sequential.into_reader();

        // Cuts of one node (a chunk spans many runs), mid-chunk and
        // chunk-sized, plus empty runs.
        for cut in [1usize, 3, 100, 256, 1000, 9000] {
            let mut store = SortedStore::new();
            let mut builder = SegmentBuilder::default();
            for run in nodes.chunks(cut) {
                for &(id, coord) in run {
                    builder.push(NodeId::new(id), coord).unwrap();
                }
                store.apply(builder.take()).unwrap();
                store.apply(builder.take()).unwrap();
            }
            assert_eq!(store.node_count(), nodes.len() as u64);
            let reader = store.into_reader();
            for &(id, coord) in &nodes {
                assert_eq!(
                    reader.get_id(NodeId::new(id)),
                    Some(coord),
                    "cut {cut} id {id}"
                );
                assert_eq!(
                    reader.get_id(NodeId::new(id + 1)),
                    sequential.get_id(NodeId::new(id + 1)),
                    "cut {cut} id {}",
                    id + 1
                );
            }
            assert_eq!(reader.group_count(), sequential.group_count());
        }
    }

    #[test]
    fn a_run_starting_at_or_below_the_previous_run_is_refused_first() {
        let mut store = SortedStore::new();
        let mut builder = SegmentBuilder::default();
        builder.push(NodeId::new(100), LatLonE7::new(1, 1)).unwrap();
        store.apply(builder.take()).unwrap();

        // The run's first node also breaks the id cap, which the sequential
        // store would check only after order.
        let cap = i64::try_from(SORTED_NODE_ID_LIMIT).unwrap();
        builder.push(NodeId::new(99), LatLonE7::new(2, 2)).unwrap();
        let built = builder.take();
        let err = store.apply(built).unwrap_err();
        assert!(matches!(
            err,
            NodeStoreError::NotIncreasing {
                node_id: 99,
                previous: 100
            }
        ));
        let mut store = SortedStore::new();
        builder.push(NodeId::new(100), LatLonE7::new(1, 1)).unwrap();
        store.apply(builder.take()).unwrap();
        assert!(matches!(
            builder.push(NodeId::new(cap), LatLonE7::new(2, 2)),
            Err(NodeStoreError::IdCap { .. })
        ));
        let failed_run = builder.take();
        // Above the seam, the cap refusal is the builder's; nothing was stored.
        store.apply(failed_run).unwrap();
        assert_eq!(store.node_count(), 1);
    }

    #[test]
    fn a_negative_first_node_leaves_no_seam_to_check() {
        let mut store = SortedStore::new();
        let mut builder = SegmentBuilder::default();
        builder.push(NodeId::new(100), LatLonE7::new(1, 1)).unwrap();
        store.apply(builder.take()).unwrap();
        assert!(matches!(
            builder.push(NodeId::new(-5), LatLonE7::new(2, 2)),
            Err(NodeStoreError::NegativeId { node_id: -5 })
        ));
        store.apply(builder.take()).unwrap();
        assert_eq!(store.node_count(), 1);
    }
}
