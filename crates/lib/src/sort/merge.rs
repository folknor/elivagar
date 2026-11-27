use super::*;

// ---------------------------------------------------------------------------
// PartitionMergeReader - k-way merge of sorted chunk files
// ---------------------------------------------------------------------------

/// One merge input: its chunk reader and its current record, held in a
/// buffer the source reuses for every record it reads.
struct MergeSource {
    reader: ChunkReader,
    key: SortKey,
    buf: Vec<u8>,
    len: usize,
}

impl MergeSource {
    fn data(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Read the next record into this source's buffer; false at its end.
    fn advance(&mut self) -> Result<bool, ChunkStoreError> {
        match self.reader.read_record_into(&mut self.buf)? {
            Some((key, len)) => {
                self.key = key;
                self.len = len;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

/// The merge order: the smaller record first by `record_cmp` (key, then
/// payload bytes), and between identical records the source with the LARGER
/// index first - the order the earlier `BinaryHeap` of boxed records
/// produced, kept exactly. Source indices are never renumbered, so an
/// exhausted source leaves the others' ranks unchanged.
fn merge_before(sources: &[MergeSource], a: usize, b: usize) -> bool {
    let (sa, sb) = (&sources[a], &sources[b]);
    match record_cmp(sa.key, sa.data(), sb.key, sb.data()) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => a > b,
    }
}

struct PartitionMergeReader {
    sources: Vec<MergeSource>,
    /// Binary min-heap, by `merge_before`, of the indices of sources that
    /// hold a record. A source's record is never changed while its index is
    /// in the heap except at the root, which is re-sifted at once.
    heap: Vec<usize>,
}

impl PartitionMergeReader {
    /// Prime the merge heap from already-open (and possibly skipped-into)
    /// chunk readers.
    fn from_chunk_readers(chunk_readers: Vec<ChunkReader>) -> Result<Self, ChunkStoreError> {
        SORT_MERGE_MAX_FANIN.fetch_max(
            u64::try_from(chunk_readers.len()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        let mut sources = Vec::with_capacity(chunk_readers.len());
        let mut heap = Vec::with_capacity(chunk_readers.len());
        for reader in chunk_readers {
            let mut source = MergeSource {
                reader,
                key: SortKey::from_raw(0),
                buf: Vec::new(),
                len: 0,
            };
            let live = source.advance()?;
            if live {
                heap.push(sources.len());
            }
            sources.push(source);
        }
        let mut merge = Self { sources, heap };
        for i in (0..merge.heap.len() / 2).rev() {
            merge.sift_down(i);
        }
        Ok(merge)
    }

    fn sift_down(&mut self, mut i: usize) {
        let n = self.heap.len();
        loop {
            let left = 2 * i + 1;
            if left >= n {
                return;
            }
            let right = left + 1;
            let mut best = left;
            if right < n && merge_before(&self.sources, self.heap[right], self.heap[left]) {
                best = right;
            }
            if merge_before(&self.sources, self.heap[best], self.heap[i]) {
                self.heap.swap(i, best);
                i = best;
            } else {
                return;
            }
        }
    }

    /// The key of the next record, without consuming it.
    fn peek_key(&self) -> Option<SortKey> {
        self.heap.first().map(|&idx| self.sources[idx].key)
    }

    /// Append the next record's payload to `out` and return its key and
    /// byte range there, then advance its source. On an error the payload
    /// may already be in `out`: the caller discards `out`'s contents, as
    /// every caller does with a batch whose read failed.
    fn next_into(
        &mut self,
        out: &mut Vec<u8>,
    ) -> Result<Option<(SortKey, std::ops::Range<usize>)>, ChunkStoreError> {
        let Some(&idx) = self.heap.first() else {
            return Ok(None);
        };
        let key = self.sources[idx].key;
        let start = out.len();
        out.extend_from_slice(self.sources[idx].data());
        let end = out.len();
        if !self.sources[idx].advance()? {
            let last = self.heap.pop().expect("heap holds the root");
            if !self.heap.is_empty() {
                self.heap[0] = last;
            }
        }
        self.sift_down(0);
        Ok(Some((key, start..end)))
    }

    fn new(
        sources: &[SortPartitionSource],
        compression: ChunkCompression,
        tile_range: (u64, u64),
    ) -> Result<Self, ChunkStoreError> {
        let mut chunk_readers = Vec::with_capacity(sources.len());
        for source in sources {
            chunk_readers.push(ChunkReader::open_source(source, compression, tile_range)?);
        }
        Self::from_chunk_readers(chunk_readers)
    }

    fn next(&mut self) -> Result<Option<SortRecord>, ChunkStoreError> {
        let mut data = Vec::new();
        Ok(self.next_into(&mut data)?.map(|(key, _)| SortRecord {
            key,
            data: data.into_boxed_slice(),
        }))
    }
}

/// One tile-id range partition of sort chunk files.
#[derive(Clone)]
pub struct SortPartition {
    pub index: usize,
    sources: Vec<SortPartitionSource>,
}

impl SortPartition {
    /// Total on-disk source bytes behind this partition: exact record bytes
    /// for uncompressed chunks, compressed frame bytes otherwise. The
    /// assemble split threshold uses this as a size signal.
    pub fn record_bytes(&self) -> u64 {
        self.sources.iter().map(|source| source.byte_extent).sum()
    }

    pub(crate) fn source_seeks(&self, compression: ChunkCompression) -> Vec<SourceSeek> {
        self.sources
            .iter()
            .cloned()
            .map(|source| SourceSeek::new(source, compression, self.index))
            .collect()
    }
}

/// A reader for one partition's chunk files.
pub struct SortPartitionReader {
    inner: PartitionMergeReader,
}

impl SortPartitionReader {
    pub fn open(
        partition: &SortPartition,
        compression: ChunkCompression,
    ) -> Result<Self, ChunkStoreError> {
        Ok(Self {
            inner: PartitionMergeReader::new(
                &partition.sources,
                compression,
                partition_tile_range(partition.index),
            )?,
        })
    }

    pub(crate) fn open_slices(
        slices: &[SortSourceSlice],
        compression: ChunkCompression,
        tile_range: (u64, u64),
    ) -> Result<Self, ChunkStoreError> {
        let mut chunk_readers = Vec::with_capacity(slices.len());
        for slice in slices {
            let mut reader =
                ChunkReader::open_source(&slice.source, compression, slice.tile_range)?;
            if slice.skip_records > 0 {
                reader.skip_records(slice.skip_records)?;
            }
            // Compressed sources start at the frame boundary and discard
            // records before the piece; uncompressed slices seek to the first
            // record and carry a narrowed section count.
            reader.tile_range = tile_range;
            reader.remaining = slice.take_records;
            chunk_readers.push(reader);
        }
        Ok(Self {
            inner: PartitionMergeReader::from_chunk_readers(chunk_readers)?,
        })
    }

    /// The next record as an owned allocation. For tests and tools; the
    /// assemble hot path uses [`Self::peek_key`] and [`Self::next_into`].
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<SortRecord>, ChunkStoreError> {
        self.inner.next()
    }

    /// The next record's key, without consuming it, so a caller can choose
    /// where the payload goes (assemble closes a batch at a tile boundary
    /// before the next tile's first payload lands in it).
    pub fn peek_key(&self) -> Option<SortKey> {
        self.inner.peek_key()
    }

    /// Append the next record's payload to `out`; returns its key and byte
    /// range in `out`. On an error the payload may already be appended and
    /// `out` must be discarded.
    pub fn next_into(
        &mut self,
        out: &mut Vec<u8>,
    ) -> Result<Option<(SortKey, std::ops::Range<usize>)>, ChunkStoreError> {
        self.inner.next_into(out)
    }
}

/// Per-partition source table built from the current chunk files' own
/// headers (filename grammar plus each multi file's section table); nothing
/// persisted outside the files indexes them.
/// Unpartitioned names and incompatible split zooms are rejected.
pub struct SortReader {
    partitions: Vec<Vec<SortPartitionSource>>,
}

impl SortReader {
    /// Open all chunk files found in a directory and create a merge reader.
    ///
    /// `expected_chunks`: if `Some(n)`, verifies exactly `n` contiguous chunk files exist.
    /// Detects stale leftover chunks from a previous run that could silently contaminate
    /// the merge. Pass `None` to skip validation (not recommended for `--skip-to sort`).
    pub fn from_dir(
        tmp_dir: &Path,
        expected_chunks: Option<usize>,
        compression: ChunkCompression,
    ) -> Result<Self, ChunkStoreError> {
        let by_id = chunk_files_by_id(tmp_dir)?;
        if let Some(expected) = expected_chunks {
            for i in 0..expected {
                if by_id.get(i).and_then(Option::as_ref).is_none() {
                    return Err(ChunkStoreError::new(
                        ChunkStoreErrorKind::Missing,
                        format!(
                            "chunk count mismatch: missing chunk {i} but checkpoint expects {expected}. \
                             Stale chunks from a previous run may be present - \
                             run a full pipeline (without --skip-to) to regenerate.",
                        ),
                    ));
                }
            }
            if by_id.len() > expected && by_id[expected..].iter().any(Option::is_some) {
                let found = by_id.iter().filter(|entry| entry.is_some()).count();
                return Err(ChunkStoreError::new(
                    ChunkStoreErrorKind::CountMismatch,
                    format!(
                        "chunk count mismatch: found {found} but checkpoint expects {expected}. \
                         Stale chunks from a previous run may be present - \
                         run a full pipeline (without --skip-to) to regenerate.",
                    ),
                ));
            }
        }
        let chunk_paths: Vec<PathBuf> = by_id
            .iter()
            .filter_map(|entry| entry.as_ref().map(|(_, path)| path.clone()))
            .collect();
        Self::new(&chunk_paths, compression)
    }

    /// Read every chunk file's header into the source table. Merge cursors open lazily per partition.
    pub(super) fn new(
        chunk_paths: &[PathBuf],
        compression: ChunkCompression,
    ) -> Result<Self, ChunkStoreError> {
        let mut partitions = vec![Vec::new(); SORT_PARTITIONS];
        for path in chunk_paths {
            match parse_chunk_filename(path)?.map(|(_, kind)| kind) {
                Some(ChunkFileKind::Partition(partition)) => {
                    // Preserve eager validation of the whole-file count prefix.
                    let _ = ChunkReader::open(path, compression)?;
                    let byte_extent = fs::metadata(path)
                        .map_err(ChunkStoreError::open)?
                        .len()
                        .saturating_sub(4);
                    partitions[partition]
                        .push(SortPartitionSource::whole(path.clone(), byte_extent));
                }
                Some(ChunkFileKind::Multi) => {
                    for section in read_multi_chunk_sections(path, compression)? {
                        if section.count > 0 {
                            partitions[section.partition]
                                .push(SortPartitionSource::section(path.clone(), section));
                        }
                    }
                }
                None => {
                    return Err(ChunkStoreError::new(
                        ChunkStoreErrorKind::Stale,
                        format!("sort chunk requires a partition suffix: {}", path.display()),
                    ));
                }
            }
        }
        Ok(Self { partitions })
    }

    /// Take the ordered, nonempty partition groups for parallel assembly.
    pub fn take_partitions(&mut self) -> Vec<SortPartition> {
        std::mem::take(&mut self.partitions)
            .into_iter()
            .enumerate()
            .filter(|(_, sources)| !sources.is_empty())
            .map(|(index, sources)| SortPartition { index, sources })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::shortbread::Layer;
    use crate::sort::key::PARTITION_BASES;
    use crate::tiling::{PROFILE_ID_END, TileId, zoom_ids};

    /// Raw-id spelling for fixtures; the real constructor takes a `TileId`
    /// and a `Layer`.
    fn make_sort_key(tile_id: u64, layer: u8, priority: u8) -> SortKey {
        SortKey::new(
            TileId::new(tile_id).expect("sort test operation"),
            Layer::ALL[usize::from(layer)],
            priority,
        )
    }

    fn partition_from_key(key: SortKey) -> usize {
        key.partition()
    }

    fn partition_start(partition: usize) -> u64 {
        partition_start_tile_id(partition).raw()
    }

    fn key_bytes(key: SortKey) -> [u8; 8] {
        key.raw().to_le_bytes()
    }

    fn raw_keys(keys: &[SortKey]) -> Vec<u64> {
        keys.iter().map(|key| key.raw()).collect()
    }

    fn payload_ref(key: SortKey, offset: usize, len: usize) -> PayloadRef {
        PayloadRef { key, offset, len }
    }

    fn base(zoom: usize) -> u64 {
        zoom_ids(u8::try_from(zoom).expect("sort test operation")).0
    }

    fn chunk_path_for_id(dir: &Path, id: usize) -> Option<PathBuf> {
        chunk_files_by_id(dir)
            .expect("sort test operation")
            .get(id)
            .and_then(Option::as_ref)
            .map(|(_, path)| path.clone())
    }

    fn chunk_kind_for_id(dir: &Path, id: usize) -> Option<ChunkFileKind> {
        chunk_files_by_id(dir)
            .expect("sort test operation")
            .get(id)
            .and_then(Option::as_ref)
            .map(|(kind, _)| *kind)
    }

    fn collect_records(mut reader: SortReader, compression: ChunkCompression) -> Vec<SortRecord> {
        let mut out = Vec::new();
        for partition in reader.take_partitions() {
            let mut reader =
                SortPartitionReader::open(&partition, compression).expect("sort test operation");
            while let Some(record) = reader.next().expect("sort test operation") {
                out.push(record);
            }
        }
        out
    }

    fn collect_keys(reader: SortReader, compression: ChunkCompression) -> Vec<SortKey> {
        collect_records(reader, compression)
            .into_iter()
            .map(|record| record.key)
            .collect()
    }

    #[test]
    fn sort_key_round_trip() {
        let last_layer = u8::try_from(Layer::count() - 1).expect("sort test operation");
        let cases: Vec<(u64, u8, u8)> = vec![
            (0, 0, 0),
            (1, 2, 3),
            (PROFILE_ID_END - 1, last_layer, 0xFF),
            (42, 7, 128),
            (1_000_000, 0, 255),
        ];
        for (tile_id, layer, priority) in cases {
            let key = make_sort_key(tile_id, layer, priority);
            assert_eq!(
                key.tile().raw(),
                tile_id,
                "tile_id mismatch for ({tile_id}, {layer}, {priority})"
            );
            assert_eq!(
                key.layer(),
                Some(Layer::ALL[usize::from(layer)]),
                "layer mismatch for ({tile_id}, {layer}, {priority})"
            );
            assert_eq!(key.layer_byte(), layer);
            assert_eq!(
                key.rank(),
                priority,
                "priority mismatch for ({tile_id}, {layer}, {priority})"
            );
        }
        // A layer byte no Layer has decodes, but names no layer.
        let forged = SortKey::from_raw(0xFF << 8);
        assert_eq!(forged.layer_byte(), 0xFF);
        assert_eq!(forged.layer(), None);
    }

    /// The 48-bit key field would silently drop the high bits of a z24+ id
    /// and the partitions cover z0-z14 only, so a tile beyond the profile's
    /// top zoom is refused at minting and at partitioning, not clamped.
    #[test]
    fn keys_beyond_the_profile_zoom_are_refused() {
        let first_z15 = TileId::at(15, 0, 0);
        assert!(std::panic::catch_unwind(|| SortKey::new(first_z15, Layer::ALL[0], 0)).is_err());
        let forged = SortKey::from_raw(first_z15.raw() << 16);
        assert!(std::panic::catch_unwind(|| partition_from_key(forged)).is_err());
        let last_z14 = make_sort_key(PROFILE_ID_END - 1, 0, 0);
        assert_eq!(partition_from_key(last_z14), SORT_PARTITIONS - 1);
    }

    #[test]
    fn merge_order_is_chunk_assignment_independent() {
        fn merged(dir: &Path, chunks: &[&[(&[u8], SortKey)]]) -> Vec<(SortKey, Vec<u8>)> {
            let mut paths = Vec::new();
            for (idx, chunk) in chunks.iter().enumerate() {
                let mut records: Vec<SortRecord> = chunk
                    .iter()
                    .map(|(data, key)| SortRecord {
                        key: *key,
                        data: Box::from(*data),
                    })
                    .collect();
                let path = chunk_path(dir, idx, partition_from_key(records[0].key));
                write_sorted_chunk(&mut records, &path, ChunkCompression::None)
                    .expect("sort test operation");
                paths.push(path);
            }
            let reader =
                SortReader::new(&paths, ChunkCompression::None).expect("sort test operation");
            let mut result = Vec::new();
            for record in collect_records(reader, ChunkCompression::None) {
                result.push((record.key, record.data.into_vec()));
            }
            result
        }

        let key = make_sort_key(7, 11, 2);
        let other = make_sort_key(7, 11, 3);
        let left = tempfile::tempdir().expect("sort test operation");
        let right = tempfile::tempdir().expect("sort test operation");
        let first = merged(
            left.path(),
            &[
                &[(b"c", key), (b"a", key)],
                &[(b"d", key), (b"b", key), (b"z", other)],
            ],
        );
        let second = merged(
            right.path(),
            &[
                &[(b"z", other), (b"b", key)],
                &[(b"d", key)],
                &[(b"a", key), (b"c", key)],
            ],
        );
        assert_eq!(first, second);
        assert_eq!(
            first,
            vec![
                (key, b"a".to_vec()),
                (key, b"b".to_vec()),
                (key, b"c".to_vec()),
                (key, b"d".to_vec()),
                (other, b"z".to_vec()),
            ]
        );
    }

    #[test]
    fn spill_threshold_preserves_merged_records() {
        let key = make_sort_key(7, 11, 2);
        let other = make_sort_key(8, 11, 2);
        // Equal keys and equal payload prefixes exercise the full byte
        // comparison. An exact duplicate must survive either chunk layout.
        let batches = [
            [(key, b"abcdefghd"), (other, b"abcdefghz")],
            [(key, b"abcdefghb"), (key, b"abcdefgha")],
            [(key, b"abcdefghc"), (key, b"abcdefghb")],
        ];
        let expected = [
            (key, b"abcdefgha"),
            (key, b"abcdefghb"),
            (key, b"abcdefghb"),
            (key, b"abcdefghc"),
            (key, b"abcdefghd"),
            (other, b"abcdefghz"),
        ]
        .map(|(key, data)| (key, data.as_slice()));

        for compression in [
            ChunkCompression::None,
            ChunkCompression::Lz4,
            ChunkCompression::Snappy,
        ] {
            for (budget, expected_chunks) in [(1, batches.len()), (1024, 1)] {
                let dir = tempfile::Builder::new()
                    .prefix("spill-threshold")
                    .tempdir_in(".")
                    .expect("test directory");
                let mut writer = SortWriter::new(dir.path(), budget, compression).expect("writer");
                let spill = SpillCoalescer::new(writer.chunk_sink(), budget);
                for batch in batches {
                    let mut payload = Vec::new();
                    let records = batch.map(|(key, data)| {
                        let record = payload_ref(key, payload.len(), data.len());
                        payload.extend_from_slice(data);
                        record
                    });
                    spill.append(&records, &payload);
                }
                let paths = spill.finish().expect("finish spill");
                assert_eq!(paths.len(), expected_chunks);
                writer.adopt_chunk_files(paths);

                let reader = writer.finish().expect("finish writer");
                let records = collect_records(reader, compression);
                let actual: Vec<_> = records
                    .iter()
                    .map(|record| (record.key, record.data.as_ref()))
                    .collect();
                assert_eq!(actual.as_slice(), expected.as_slice());
            }
        }
    }

    #[test]
    fn index_heap_merge_equals_a_global_record_sort() {
        // Many chunks, few distinct keys (heavy ties resolved by payload),
        // payload lengths that rise and fall so each source buffer is
        // overwritten by shorter records after longer ones.
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut step = || {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            rng >> 33
        };
        let dir = tempfile::tempdir().expect("sort test operation");
        let mut all: Vec<(SortKey, Vec<u8>)> = Vec::new();
        let mut paths = Vec::new();
        for idx in 0..23 {
            let mut records: Vec<SortRecord> = (0..40)
                .map(|_| {
                    // One tile, so every chunk file is one partition's.
                    let key = make_sort_key(7, 11, u8::try_from(step() % 3).unwrap());
                    let len = usize::try_from(step() % 70).unwrap();
                    let data: Vec<u8> = (0..len)
                        .map(|_| u8::try_from(step() % 4).unwrap())
                        .collect();
                    SortRecord {
                        key,
                        data: data.into_boxed_slice(),
                    }
                })
                .collect();
            for r in &records {
                all.push((r.key, r.data.to_vec()));
            }
            let path = chunk_path(dir.path(), idx, partition_from_key(records[0].key));
            write_sorted_chunk(&mut records, &path, ChunkCompression::None)
                .expect("sort test operation");
            paths.push(path);
        }
        all.sort_by(|a, b| key::record_cmp(a.0, &a.1, b.0, &b.1));

        let reader = SortReader::new(&paths, ChunkCompression::None).expect("sort test operation");
        let merged: Vec<(SortKey, Vec<u8>)> = collect_records(reader, ChunkCompression::None)
            .into_iter()
            .map(|r| (r.key, r.data.into_vec()))
            .collect();
        assert_eq!(merged, all);

        // The lending path appends the same records, in the same order, into
        // one slab.
        let mut reader =
            SortReader::new(&paths, ChunkCompression::None).expect("sort test operation");
        let mut slab = Vec::new();
        let mut lent = Vec::new();
        for partition in reader.take_partitions() {
            let mut partition_reader =
                SortPartitionReader::open(&partition, ChunkCompression::None).unwrap();
            while let Some(peeked) = partition_reader.peek_key() {
                let (key, range) = partition_reader.next_into(&mut slab).unwrap().unwrap();
                assert_eq!(key, peeked);
                lent.push((key, slab[range].to_vec()));
            }
        }
        assert_eq!(lent, all);
    }

    #[test]
    fn partition_from_key_uses_split_z_hilbert_prefixes() {
        assert_eq!(SORT_PARTITIONS, 136_533);

        // One z7 prefix at z14 spans 4^(14-7) = 16,384 child tile ids.
        let z14_base = base(14);
        let first = partition_from_key(make_sort_key(z14_base, 0, 0));
        let last_same_prefix = partition_from_key(make_sort_key(z14_base + 16_383, 0, 0));
        let next_prefix = partition_from_key(make_sort_key(z14_base + 16_384, 0, 0));
        assert_eq!(first, PARTITION_BASES[14]);
        assert_eq!(last_same_prefix, first);
        assert_eq!(next_prefix, first + 1);
        assert_eq!(
            partition_next_key(first),
            make_sort_key(z14_base + 16_384, 0, 0)
        );
        // The largest key a tile can carry, layer and rank bytes both full.
        let last_of_prefix = SortKey::from_raw(((z14_base + 16_383) << 16) | 0xFFFF);
        assert!(last_of_prefix < partition_next_key(first));

        // One z7 prefix at z13 spans 4^(13-7) = 4,096 child tile ids.
        let z13_base = base(13);
        let z13_first = partition_from_key(make_sort_key(z13_base, 0, 0));
        let z13_next = partition_from_key(make_sort_key(z13_base + 4_096, 0, 0));
        assert_eq!(z13_first, PARTITION_BASES[13]);
        assert_eq!(z13_next, z13_first + 1);
        assert_eq!(
            partition_next_key(z13_first),
            make_sort_key(z13_base + 4_096, 0, 0)
        );
    }

    #[test]
    fn partition_ids_are_monotonic_across_zoom_boundaries() {
        let mut previous = 0usize;
        let mut first = true;
        for zoom in 0usize..15 {
            let start = base(zoom);
            let end = base(zoom + 1) - 1;
            let step = ((end - start) / 17).max(1);
            let mut tile_id = start;
            loop {
                let partition = partition_from_key(make_sort_key(tile_id, 0, 0));
                if !first {
                    assert!(
                        partition >= previous,
                        "partition order moved backward at tile_id {tile_id}: {partition} < {previous}",
                    );
                }
                first = false;
                previous = partition;
                if tile_id == end {
                    break;
                }
                tile_id = (tile_id + step).min(end);
            }
        }
    }

    #[test]
    fn unsupported_chunk_names_are_rejected() {
        let dir = tempfile::tempdir().expect("create tempdir");
        for name in [
            "chunk_0000.bin",
            "chunk_0000_p227.bin",
            "chunk_0000_z6p00000.bin",
            "chunk_0000_z6m.bin",
            "chunk_0000_z7p999999.bin",
        ] {
            let path = dir.path().join(name);
            assert_eq!(
                parse_chunk_filename(&path)
                    .expect_err("reject chunk name")
                    .kind(),
                ChunkStoreErrorKind::Stale
            );
            fs::write(&path, []).expect("sort test operation");
            let error = SortReader::from_dir(dir.path(), Some(1), ChunkCompression::None)
                .err()
                .expect("unsupported chunk name must refuse directory loading");
            assert_eq!(error.kind(), ChunkStoreErrorKind::Stale);
            fs::remove_file(path).expect("sort test operation");
        }
    }

    #[test]
    fn corrupt_multi_section_tables_are_refused() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer = SortWriter::new(dir.path(), 1_000_000, ChunkCompression::None)
            .expect("sort test operation");
        let p0 = PARTITION_BASES[14];
        for key in [
            make_sort_key(partition_start(p0), 0, 0),
            make_sort_key(partition_start(p0 + 1), 0, 0),
        ] {
            writer
                .push(SortRecord {
                    key,
                    data: Box::from(key_bytes(key).as_slice()),
                })
                .expect("sort test operation");
        }
        writer.flush().expect("sort test operation");
        let path = chunk_files_by_id(dir.path()).expect("sort test operation")[0]
            .as_ref()
            .expect("chunk 0")
            .1
            .clone();
        let good = fs::read(&path).expect("sort test operation");
        // Table: magic (8), section count (4), then per section partition
        // (4), record count (4), offset (8).
        // Each corruption overwrites bytes at an offset.
        let corruptions = [
            ("sections exceed", 8, u32::MAX.to_le_bytes().to_vec()),
            ("follows partition", 28, good[12..16].to_vec()),
            ("does not follow offset", 36, good[20..28].to_vec()),
            ("header ends", 20, 0u64.to_le_bytes().to_vec()),
            ("zero records", 16, 0u32.to_le_bytes().to_vec()),
        ];
        assert!(SortReader::from_dir(dir.path(), Some(1), ChunkCompression::None).is_ok());
        for (needle, at, patch) in corruptions {
            let mut bytes = good.clone();
            bytes[at..at + patch.len()].copy_from_slice(&patch);
            fs::write(&path, &bytes).expect("sort test operation");
            let err = SortReader::from_dir(dir.path(), Some(1), ChunkCompression::None)
                .err()
                .expect("corrupt table must be refused");
            assert_eq!(err.kind(), ChunkStoreErrorKind::Corrupt, "{needle}");
            assert!(err.to_string().contains(needle), "{needle}: {err}");
        }
    }

    #[test]
    fn uncompressed_writer_coalesces_partition_sections_into_one_file() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer = SortWriter::new(dir.path(), 1_000_000, ChunkCompression::None)
            .expect("sort test operation");

        let p0 = PARTITION_BASES[14];
        let p1 = p0 + 1;
        let k0 = make_sort_key(partition_start(p0), 0, 0);
        let k1 = make_sort_key(partition_start(p1), 0, 0);
        let k1b = make_sort_key(partition_start(p1) + 7, 2, 3);

        for key in [k1b, k0, k1] {
            writer
                .push(SortRecord {
                    key,
                    data: Box::from(key_bytes(key).as_slice()),
                })
                .expect("sort test operation");
        }
        writer.flush().expect("sort test operation");

        assert_eq!(writer.chunk_count(), 1);
        assert_eq!(chunk_kind_for_id(dir.path(), 0), Some(ChunkFileKind::Multi));

        let reader = SortReader::from_dir(dir.path(), Some(1), ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(
            collect_keys(reader, ChunkCompression::None),
            vec![k0, k1, k1b]
        );

        let mut reader = SortReader::from_dir(dir.path(), Some(1), ChunkCompression::None)
            .expect("sort test operation");
        let partitions = reader.take_partitions();
        assert_eq!(partitions.len(), 2);
        assert_eq!(partitions[0].index, p0);
        assert_eq!(partitions[1].index, p1);
        assert!(partitions[0].sources[0].section.is_some());
        assert!(partitions[1].sources[0].section.is_some());

        let mut part0 = SortPartitionReader::open(&partitions[0], ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(
            part0
                .next()
                .expect("sort test operation")
                .expect("p0 record")
                .key,
            k0
        );
        assert!(part0.next().expect("sort test operation").is_none());

        let mut part1 = SortPartitionReader::open(&partitions[1], ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(
            part1
                .next()
                .expect("sort test operation")
                .expect("p1 first")
                .key,
            k1
        );
        assert_eq!(
            part1
                .next()
                .expect("sort test operation")
                .expect("p1 second")
                .key,
            k1b
        );
        assert!(part1.next().expect("sort test operation").is_none());
    }

    #[test]
    fn payload_partition_writer_coalesces_sections_into_one_file() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let p0 = PARTITION_BASES[14];
        let p1 = p0 + 1;
        let k0 = make_sort_key(partition_start(p0), 0, 0);
        let k1 = make_sort_key(partition_start(p1), 0, 0);
        let mut payload = Vec::new();
        let mut records = Vec::new();
        for key in [k1, k0] {
            let off = payload.len();
            payload.extend_from_slice(&key_bytes(key));
            records.push(payload_ref(key, off, 8));
        }

        let sink = SortWriter::new(dir.path(), 1_000_000, ChunkCompression::None)
            .expect("sort test operation")
            .chunk_sink();
        let paths = write_partitioned_payload_chunks(&mut records, &payload, &sink)
            .expect("sort test operation");

        assert_eq!(paths.len(), 1);
        assert_eq!(sink.chunk_count(), 1);
        assert_eq!(chunk_kind_for_id(dir.path(), 0), Some(ChunkFileKind::Multi));
        let reader = SortReader::from_dir(dir.path(), Some(1), ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(collect_keys(reader, ChunkCompression::None), vec![k0, k1]);
    }

    fn compressed_multi_round_trip(compression: ChunkCompression) {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer =
            SortWriter::new(dir.path(), 1_000_000, compression).expect("sort test operation");

        let p0 = PARTITION_BASES[14];
        let p1 = p0 + 1;
        let k0 = make_sort_key(partition_start(p0), 0, 0);
        let k1 = make_sort_key(partition_start(p1), 0, 0);
        let k1b = make_sort_key(partition_start(p1) + 7, 2, 3);

        for key in [k1b, k0, k1] {
            writer
                .push(SortRecord {
                    key,
                    data: Box::from(key_bytes(key).as_slice()),
                })
                .expect("sort test operation");
        }
        writer.flush().expect("sort test operation");

        assert_eq!(writer.chunk_count(), 1);
        assert_eq!(chunk_kind_for_id(dir.path(), 0), Some(ChunkFileKind::Multi));

        let reader =
            SortReader::from_dir(dir.path(), Some(1), compression).expect("sort test operation");
        assert_eq!(collect_keys(reader, compression), vec![k0, k1, k1b]);

        let mut reader =
            SortReader::from_dir(dir.path(), Some(1), compression).expect("sort test operation");
        let partitions = reader.take_partitions();
        assert_eq!(partitions.len(), 2);

        let mut part0 =
            SortPartitionReader::open(&partitions[0], compression).expect("sort test operation");
        let rec = part0
            .next()
            .expect("sort test operation")
            .expect("p0 record");
        assert_eq!(rec.key, k0);
        assert_eq!(&rec.data[..], key_bytes(k0).as_slice());
        assert!(part0.next().expect("sort test operation").is_none());

        let mut part1 =
            SortPartitionReader::open(&partitions[1], compression).expect("sort test operation");
        assert_eq!(
            part1
                .next()
                .expect("sort test operation")
                .expect("p1 first")
                .key,
            k1
        );
        assert_eq!(
            part1
                .next()
                .expect("sort test operation")
                .expect("p1 second")
                .key,
            k1b
        );
        assert!(part1.next().expect("sort test operation").is_none());
    }

    #[test]
    fn lz4_writer_coalesces_partition_sections_into_one_file() {
        compressed_multi_round_trip(ChunkCompression::Lz4);
    }

    #[test]
    fn snappy_writer_coalesces_partition_sections_into_one_file() {
        compressed_multi_round_trip(ChunkCompression::Snappy);
    }

    fn compressed_single_chunk_round_trip(compression: ChunkCompression) {
        let dir = tempfile::tempdir().expect("create tempdir");
        let path = chunk_path(dir.path(), 0, partition_from_key(make_sort_key(1, 0, 0)));
        let first_key = make_sort_key(1, 0, 0);
        let second_key = make_sort_key(1, 0, 1);
        let small = vec![0x31; 128];
        let large = vec![0x72; COMPRESSED_CHUNK_BUFFER_SIZE + 32];
        let mut records = vec![
            SortRecord {
                key: second_key,
                data: large.clone().into_boxed_slice(),
            },
            SortRecord {
                key: first_key,
                data: small.clone().into_boxed_slice(),
            },
        ];

        write_sorted_chunk(&mut records, &path, compression).expect("sort test operation");
        let paths = vec![path];
        let reader = SortReader::new(&paths, compression).expect("sort test operation");
        let decoded: Vec<_> = collect_records(reader, compression)
            .into_iter()
            .map(|record| (record.key, record.data.into_vec()))
            .collect();
        assert_eq!(
            decoded,
            vec![(first_key, small.clone()), (second_key, large.clone())]
        );

        let payload_path = chunk_path(dir.path(), 1, partition_from_key(first_key));
        let payload = [large.as_slice(), small.as_slice()].concat();
        let mut payload_records = vec![
            payload_ref(second_key, 0, large.len()),
            payload_ref(first_key, large.len(), small.len()),
        ];
        write_sorted_payload_chunk(&mut payload_records, &payload, &payload_path, compression)
            .expect("sort test operation");
        let payload_paths = vec![payload_path];
        let reader = SortReader::new(&payload_paths, compression).expect("sort test operation");
        let decoded: Vec<_> = collect_records(reader, compression)
            .into_iter()
            .map(|record| (record.key, record.data.into_vec()))
            .collect();
        assert_eq!(decoded, vec![(first_key, small), (second_key, large)]);
    }

    #[test]
    fn lz4_single_chunk_writers_stream_large_payloads() {
        compressed_single_chunk_round_trip(ChunkCompression::Lz4);
    }

    #[test]
    fn snappy_single_chunk_writers_stream_large_payloads() {
        compressed_single_chunk_round_trip(ChunkCompression::Snappy);
    }

    #[test]
    fn lz4_payload_partition_writer_coalesces_sections_into_one_file() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let p0 = PARTITION_BASES[14];
        let p1 = p0 + 1;
        let k0 = make_sort_key(partition_start(p0), 0, 0);
        let k1 = make_sort_key(partition_start(p1), 0, 0);
        let mut payload = Vec::new();
        let mut records = Vec::new();
        for key in [k1, k0] {
            let off = payload.len();
            payload.extend_from_slice(&key_bytes(key));
            records.push(payload_ref(key, off, 8));
        }

        let sink = SortWriter::new(dir.path(), 1_000_000, ChunkCompression::Lz4)
            .expect("sort test operation")
            .chunk_sink();
        let paths = write_partitioned_payload_chunks(&mut records, &payload, &sink)
            .expect("sort test operation");

        assert_eq!(paths.len(), 1);
        assert_eq!(chunk_kind_for_id(dir.path(), 0), Some(ChunkFileKind::Multi));
        let reader = SortReader::from_dir(dir.path(), Some(1), ChunkCompression::Lz4)
            .expect("sort test operation");
        assert_eq!(collect_keys(reader, ChunkCompression::Lz4), vec![k0, k1]);
    }

    #[test]
    fn multi_chunk_compression_mismatch_fails_loud() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer = SortWriter::new(dir.path(), 1_000_000, ChunkCompression::Lz4)
            .expect("sort test operation");

        let p0 = PARTITION_BASES[14];
        let p1 = p0 + 1;
        for partition in [p0, p1] {
            let key = make_sort_key(partition_start(partition), 0, 0);
            writer
                .push(SortRecord {
                    key,
                    data: Box::from(key_bytes(key).as_slice()),
                })
                .expect("sort test operation");
        }
        writer.flush().expect("sort test operation");

        let err = match SortReader::from_dir(dir.path(), Some(1), ChunkCompression::None) {
            Ok(_) => panic!("mismatched compression must not open"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), ChunkStoreErrorKind::CompressionMismatch);
        assert!(
            err.to_string().contains("compress-sort-chunks"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn single_chunk_sort() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Use a large chunk size so everything fits in one chunk.
        let mut writer = SortWriter::new(dir.path(), 1_000_000, ChunkCompression::None)
            .expect("sort test operation");

        // Push 1000 records with random-ish keys.
        let mut expected_keys: Vec<u64> = Vec::with_capacity(1000);
        for i in 0u64..1000 {
            // Simple scramble: reverse bits of i within a small range.
            let key = (i.wrapping_mul(7919)) ^ (i << 3);
            expected_keys.push(key);
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(key),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }

        let reader = writer.finish().expect("sort test operation");

        // Collect all output records and verify global sort order.
        let mut output_keys: Vec<u64> = Vec::new();
        for record in collect_records(reader, ChunkCompression::None) {
            output_keys.push(record.key.raw());
        }

        assert_eq!(output_keys.len(), 1000);
        for i in 1..output_keys.len() {
            assert!(
                output_keys[i - 1] <= output_keys[i],
                "not sorted at index {i}: {} > {}",
                output_keys[i - 1],
                output_keys[i]
            );
        }

        // Verify all expected keys are present.
        expected_keys.sort();
        assert_eq!(output_keys, expected_keys);
    }

    #[test]
    fn multi_chunk_sort() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Very small chunk size forces multiple chunks.
        let mut writer =
            SortWriter::new(dir.path(), 100, ChunkCompression::None).expect("sort test operation");

        let mut expected_keys: Vec<u64> = Vec::with_capacity(500);
        for i in 0u64..500 {
            let key = (i.wrapping_mul(6271)) ^ (i << 5);
            expected_keys.push(key);
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(key),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }

        // Should have produced multiple chunk files.
        assert!(
            writer.chunk_count() > 1,
            "expected multiple chunks, got {}",
            writer.chunk_count()
        );

        let reader = writer.finish().expect("sort test operation");

        let mut output_keys: Vec<u64> = Vec::new();
        for record in collect_records(reader, ChunkCompression::None) {
            output_keys.push(record.key.raw());
        }

        assert_eq!(output_keys.len(), 500);
        for i in 1..output_keys.len() {
            assert!(
                output_keys[i - 1] <= output_keys[i],
                "not sorted at index {i}: {} > {}",
                output_keys[i - 1],
                output_keys[i]
            );
        }

        expected_keys.sort();
        assert_eq!(output_keys, expected_keys);
    }

    #[test]
    fn empty_input() {
        let dir = tempfile::tempdir().expect("create tempdir");

        let writer = SortWriter::new(dir.path(), 1_000_000, ChunkCompression::None)
            .expect("sort test operation");
        let mut reader = writer.finish().expect("sort test operation");

        assert!(reader.take_partitions().is_empty());
    }

    #[test]
    fn duplicate_keys() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Very small chunk size to force multi-chunk even with few records.
        let mut writer =
            SortWriter::new(dir.path(), 50, ChunkCompression::None).expect("sort test operation");

        // 100 records all with the same key but different data.
        for i in 0u32..100 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(42),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }

        let reader = writer.finish().expect("sort test operation");

        let mut count = 0u32;
        for record in collect_records(reader, ChunkCompression::None) {
            assert_eq!(record.key.raw(), 42);
            count += 1;
            assert_eq!(record.data.len(), 4);
        }
        assert_eq!(count, 100);
    }

    #[test]
    fn data_integrity() {
        let dir = tempfile::tempdir().expect("create tempdir");

        let mut writer =
            SortWriter::new(dir.path(), 200, ChunkCompression::None).expect("sort test operation");

        // Push records with keys and payload that can be verified.
        for i in 0u64..50 {
            let key = 50 - i; // descending keys
            let mut data = Vec::new();
            data.extend_from_slice(&key.to_le_bytes());
            data.extend_from_slice(b"payload_");
            data.extend_from_slice(&i.to_le_bytes());
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(key),
                    data: data.into_boxed_slice(),
                })
                .expect("sort test operation");
        }

        let reader = writer.finish().expect("sort test operation");

        // Records should come out sorted by key (ascending: 1, 2, ..., 50).
        let mut prev_key = 0u64;
        let mut count = 0u64;
        for record in collect_records(reader, ChunkCompression::None) {
            assert!(record.key.raw() >= prev_key);
            prev_key = record.key.raw();
            count += 1;

            // Verify the data payload starts with the key.
            let embedded_key =
                u64::from_le_bytes(record.data[..8].try_into().expect("sort test operation"));
            assert_eq!(embedded_key, record.key.raw());
        }
        assert_eq!(count, 50);
    }

    #[test]
    fn from_dir_accepts_matching_chunk_count() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer =
            SortWriter::new(dir.path(), 100, ChunkCompression::None).expect("sort test operation");
        for i in 0u64..200 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        let n = writer.chunk_count();
        assert!(n > 1, "need multiple chunks for meaningful test");
        // finish() consumes writer but chunks remain on disk
        let _ = writer.finish().expect("sort test operation");

        // Exact match passes
        let reader = SortReader::from_dir(dir.path(), Some(n), ChunkCompression::None);
        assert!(reader.is_ok());
    }

    #[test]
    fn from_dir_rejects_chunk_count_mismatch() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer =
            SortWriter::new(dir.path(), 100, ChunkCompression::None).expect("sort test operation");
        for i in 0u64..200 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        let n = writer.chunk_count();
        let _ = writer.finish().expect("sort test operation");

        // Wrong count is rejected
        let result = SortReader::from_dir(dir.path(), Some(n + 5), ChunkCompression::None);
        let err = result
            .err()
            .expect("expected error for mismatched chunk count");
        assert_eq!(err.kind(), ChunkStoreErrorKind::Missing);
        let msg = err.to_string();
        assert!(
            msg.contains("chunk count mismatch"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn from_dir_skips_validation_when_none() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer =
            SortWriter::new(dir.path(), 100, ChunkCompression::None).expect("sort test operation");
        for i in 0u64..200 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        let _ = writer.finish().expect("sort test operation");

        // None skips validation - always succeeds
        let reader = SortReader::from_dir(dir.path(), None, ChunkCompression::None);
        assert!(reader.is_ok());
    }

    #[test]
    fn flush_makes_chunk_count_accurate() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer = SortWriter::new(dir.path(), 10_000_000, ChunkCompression::None)
            .expect("sort test operation");

        // Push some records (below chunk threshold)
        for i in 0u64..100 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        assert_eq!(writer.chunk_count(), 0, "no auto-flush yet");

        // Explicit flush
        writer.flush().expect("sort test operation");
        assert_eq!(writer.chunk_count(), 1, "flush should create a chunk");

        // Double flush is a no-op
        writer.flush().expect("sort test operation");
        assert_eq!(writer.chunk_count(), 1, "flush on empty buffer is no-op");

        // finish() after flush doesn't add another chunk
        let count_before = writer.chunk_count();
        let _ = writer.finish().expect("sort test operation");
        // Can't check count after finish (consumed), but from_dir validates
        let reader = SortReader::from_dir(dir.path(), Some(count_before), ChunkCompression::None);
        assert!(reader.is_ok(), "count before finish should match disk");
    }

    #[test]
    fn flush_then_push_then_finish() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer = SortWriter::new(dir.path(), 10_000_000, ChunkCompression::None)
            .expect("sort test operation");

        // First batch
        for i in 0u64..50 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        writer.flush().expect("sort test operation");
        assert_eq!(writer.chunk_count(), 1);

        // Second batch
        for i in 50u64..100 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }

        // finish() flushes the second batch
        let reader = writer.finish().expect("sort test operation");

        // All 100 records should be readable in sorted order
        assert_eq!(collect_records(reader, ChunkCompression::None).len(), 100);
    }

    #[test]
    fn resume_keeps_checkpoint_chunks_and_deletes_leftovers() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Create 3 chunks on disk.
        let mut writer =
            SortWriter::new(dir.path(), 120, ChunkCompression::None).expect("sort test operation");
        for i in 0u64..300 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        let total_chunks = writer.chunk_count();
        assert!(total_chunks >= 3, "expected >=3 chunks, got {total_chunks}");
        let _ = writer.finish().expect("sort test operation");

        // Resume from checkpoint that keeps only first 2 chunks.
        let resumed = SortWriter::resume(dir.path(), 120, 2, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(resumed.chunk_count(), 2);

        // Chunk id 2 should have been deleted as stale leftover.
        assert!(chunk_path_for_id(dir.path(), 2).is_none());
        // checkpoint chunks must still exist.
        assert!(chunk_path_for_id(dir.path(), 0).is_some());
        assert!(chunk_path_for_id(dir.path(), 1).is_some());
    }

    #[test]
    fn resume_fails_if_required_chunk_missing() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Create two chunks, then remove chunk_0001 to simulate corrupted checkpoint state.
        let mut writer =
            SortWriter::new(dir.path(), 120, ChunkCompression::None).expect("sort test operation");
        for i in 0u64..200 {
            writer
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        assert!(writer.chunk_count() >= 2);
        let _ = writer.finish().expect("sort test operation");
        let missing_path = chunk_path_for_id(dir.path(), 1).expect("chunk 1 exists");
        std::fs::remove_file(missing_path).expect("sort test operation");

        let err = SortWriter::resume(dir.path(), 120, 2, ChunkCompression::None)
            .err()
            .expect("resume should fail");
        assert_eq!(err.kind(), ChunkStoreErrorKind::Missing);
        assert!(err.to_string().contains("missing chunk file"));
    }

    #[test]
    fn resume_allows_empty_checkpoint() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let writer = SortWriter::resume(dir.path(), 1024, 0, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(writer.chunk_count(), 0);
        let reader = writer.finish().expect("sort test operation");
        let keys = collect_keys(reader, ChunkCompression::None);
        assert!(keys.is_empty());
    }

    #[test]
    fn resume_start_chunk_zero_deletes_stale_chunks() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Seed stale chunks from a previous interrupted run.
        let mut seeded =
            SortWriter::new(dir.path(), 120, ChunkCompression::None).expect("sort test operation");
        for i in 0u64..200 {
            seeded
                .push(SortRecord {
                    key: SortKey::from_raw(i),
                    data: Box::from(i.to_le_bytes().as_slice()),
                })
                .expect("sort test operation");
        }
        assert!(seeded.chunk_count() >= 2, "expected stale chunks to exist");
        let _ = seeded.finish().expect("sort test operation");
        assert!(chunk_path_for_id(dir.path(), 0).is_some());

        // Empty-checkpoint resume should prune all stale chunks and start clean.
        let resumed = SortWriter::resume(dir.path(), 120, 0, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(resumed.chunk_count(), 0);
        assert!(chunk_path_for_id(dir.path(), 0).is_none());
        assert!(chunk_path_for_id(dir.path(), 1).is_none());

        // New writes should restart at chunk id zero.
        let mut resumed = resumed;
        resumed
            .push(SortRecord {
                key: SortKey::from_raw(7),
                data: Box::from(7u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");
        resumed.flush().expect("sort test operation");
        assert!(chunk_path_for_id(dir.path(), 0).is_some());
    }

    #[test]
    fn adopt_sink_written_chunks_merges_records() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Main writer with one in-memory batch.
        let mut writer = SortWriter::new(dir.path(), 10_000_000, ChunkCompression::None)
            .expect("sort test operation");
        writer
            .push(SortRecord {
                key: SortKey::from_raw(40),
                data: Box::from(40u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");
        writer
            .push(SortRecord {
                key: SortKey::from_raw(20),
                data: Box::from(20u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");

        // Concurrent producers use a clone of the store-owned sink. Each
        // producer writes its payload chunk and hands the path to the writer.
        let sink = writer.chunk_sink();
        let mut payload_a = Vec::new();
        let mut records_a = Vec::new();
        for key in [10u64, 30] {
            let offset = payload_a.len();
            payload_a.extend_from_slice(&key.to_le_bytes());
            records_a.push(payload_ref(SortKey::from_raw(key), offset, 8));
        }
        let mut paths = write_partitioned_payload_chunks(&mut records_a, &payload_a, &sink)
            .expect("sort test operation");

        let mut payload_b = Vec::new();
        let mut records_b = Vec::new();
        for key in [5u64, 50] {
            let offset = payload_b.len();
            payload_b.extend_from_slice(&key.to_le_bytes());
            records_b.push(payload_ref(SortKey::from_raw(key), offset, 8));
        }
        paths.extend(
            write_partitioned_payload_chunks(&mut records_b, &payload_b, &sink)
                .expect("sort test operation"),
        );
        writer.adopt_chunk_files(paths);
        assert_eq!(
            writer.chunk_count(),
            2,
            "adopted chunks should count immediately"
        );

        // finish flushes the writer buffer with chunk id two.
        let reader = writer.finish().expect("sort test operation");
        let keys = collect_keys(reader, ChunkCompression::None);
        assert_eq!(raw_keys(&keys), vec![5, 10, 20, 30, 40, 50]);
    }

    #[test]
    fn chunk_sink_avoids_collisions_between_producers_and_writer() {
        // Models phase12: producers and the drain writer share the chunk
        // store's sink, so no two writes claim the same chunk id.
        let dir = tempfile::tempdir().expect("create tempdir");
        // chunk_size 1 forces a flush on every push.
        let mut writer =
            SortWriter::new(dir.path(), 1, ChunkCompression::None).expect("sort test operation");
        let sink = writer.chunk_sink();
        let payload = 10u64.to_le_bytes();
        let mut task_records = vec![payload_ref(SortKey::from_raw(10), 0, payload.len())];
        let task_paths = write_partitioned_payload_chunks(&mut task_records, &payload, &sink)
            .expect("sort test operation");
        writer.adopt_chunk_files(task_paths);

        // The writer's own flushes must skip 0 (taken by the task) and use 1, 2.
        writer
            .push(SortRecord {
                key: SortKey::from_raw(20),
                data: Box::from(20u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");
        writer
            .push(SortRecord {
                key: SortKey::from_raw(30),
                data: Box::from(30u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");

        assert_eq!(writer.chunk_count(), 3, "3 distinct chunks allocated");
        for i in 0..3 {
            assert!(
                chunk_path_for_id(dir.path(), i).is_some(),
                "chunk id {i} missing - a flush collided and overwrote it"
            );
        }

        let reader = writer.finish().expect("sort test operation");
        let keys = collect_keys(reader, ChunkCompression::None);
        assert_eq!(
            raw_keys(&keys),
            vec![10, 20, 30],
            "no records lost to a collision"
        );
    }

    #[test]
    fn adopt_chunk_files_missing_or_corrupt_surfaces_error() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut writer = SortWriter::new(dir.path(), 10_000_000, ChunkCompression::None)
            .expect("sort test operation");
        writer
            .push(SortRecord {
                key: SortKey::from_raw(1),
                data: Box::from(1u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");

        let missing = chunk_path(dir.path(), 100, 0);
        writer.adopt_chunk_files(vec![missing]);
        let missing_err = writer
            .finish()
            .err()
            .expect("missing adopted chunk should fail");
        assert_eq!(missing_err.kind(), ChunkStoreErrorKind::Missing);

        let mut writer2 = SortWriter::new(dir.path(), 10_000_000, ChunkCompression::None)
            .expect("sort test operation");
        writer2
            .push(SortRecord {
                key: SortKey::from_raw(2),
                data: Box::from(2u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");

        // Corrupt chunk header (too short for u32 record count).
        let corrupt = chunk_path(dir.path(), 101, 0);
        std::fs::write(&corrupt, [0xAA, 0xBB]).expect("sort test operation");
        writer2.adopt_chunk_files(vec![corrupt]);
        let corrupt_err = writer2
            .finish()
            .err()
            .expect("corrupt adopted chunk should fail");
        assert_eq!(corrupt_err.kind(), ChunkStoreErrorKind::Corrupt);
    }
    #[test]
    fn resume_checks_retained_headers_before_removing_leftovers() {
        let dir = tempfile::Builder::new()
            .prefix("resume-headers")
            .tempdir_in(".")
            .expect("test directory");
        let retained = multi_chunk_path(dir.path(), 0);
        let leftover = multi_chunk_path(dir.path(), 1);
        fs::write(&retained, MULTI_CHUNK_MAGIC_LZ4).expect("write retained magic");
        fs::write(&leftover, b"leftover").expect("write leftover");
        let error = SortWriter::resume(dir.path(), 1024, 1, ChunkCompression::None)
            .err()
            .expect("compression mismatch");
        assert_eq!(error.kind(), ChunkStoreErrorKind::CompressionMismatch);
        assert!(leftover.exists());
        fs::write(&retained, b"short").expect("truncate retained chunk");
        let error = SortWriter::resume(dir.path(), 1024, 1, ChunkCompression::None)
            .err()
            .expect("corrupt retained header");
        assert_eq!(error.kind(), ChunkStoreErrorKind::Corrupt);
        assert!(leftover.exists());
    }

    #[test]
    fn lazy_truncation_retains_chunk_provenance() {
        let dir = tempfile::Builder::new()
            .prefix("lazy-chunk")
            .tempdir_in(".")
            .expect("test directory");
        for compression in [
            ChunkCompression::None,
            ChunkCompression::Lz4,
            ChunkCompression::Snappy,
        ] {
            let path = chunk_path(dir.path(), 0, 0);
            let mut records = [SortRecord {
                key: make_sort_key(0, 0, 0),
                data: Box::from([7u8]),
            }];
            write_sorted_chunk(&mut records, &path, compression).expect("write chunk");
            let mut reader =
                SortReader::from_dir(dir.path(), Some(1), compression).expect("admit header");
            let partition = reader.take_partitions().pop().expect("one partition");
            fs::write(&path, []).expect("truncate after admission");
            let error = SortPartitionReader::open(&partition, compression)
                .err()
                .expect("lazy read must fail");
            assert_eq!(error.kind(), ChunkStoreErrorKind::Corrupt);
            let error = crate::PipelineError::from(error);
            assert_eq!(error.kind(), crate::ErrorKind::Failed);
            assert_eq!(
                error.chunk_context(true).kind(),
                crate::ErrorKind::ResumeRefused
            );
        }
    }

    #[test]
    fn extra_chunks_are_a_typed_count_mismatch() {
        let dir = tempfile::Builder::new()
            .prefix("chunk-count")
            .tempdir_in(".")
            .expect("test directory");
        fs::write(chunk_path(dir.path(), 0, 0), []).expect("write extra chunk");
        let error = SortReader::from_dir(dir.path(), Some(0), ChunkCompression::None)
            .err()
            .expect("extra chunk refused");
        assert_eq!(error.kind(), ChunkStoreErrorKind::CountMismatch);
    }
}
