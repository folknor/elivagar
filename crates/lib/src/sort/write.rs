use super::*;
use std::sync::atomic::AtomicUsize;

/// Cloneable handle for writing chunks into a sort writer's chunk store.
///
/// The store creates this sink at its current next chunk id. Producers can
/// share clones without constructing or initializing an allocator themselves.
#[derive(Clone)]
pub struct ChunkSink<O: RecordOrder = ByteOrder> {
    tmp_dir: PathBuf,
    next_chunk_id: Arc<AtomicUsize>,
    order: PhantomData<O>,
    compression: ChunkCompression,
}

impl<O: RecordOrder> ChunkSink<O> {
    fn new(tmp_dir: PathBuf, next_chunk_id: usize, compression: ChunkCompression) -> Self {
        Self {
            tmp_dir,
            order: PhantomData,
            next_chunk_id: Arc::new(AtomicUsize::new(next_chunk_id)),
            compression,
        }
    }

    fn allocate_chunk_id(&self) -> usize {
        self.next_chunk_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn chunk_count(&self) -> usize {
        self.next_chunk_id
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// SortWriter
// ---------------------------------------------------------------------------

/// Buffered writer that accepts sort records, flushes sorted chunks to disk
/// when the buffer exceeds the target size, and produces a `SortReader` for
/// the merge phase.
pub struct SortWriter<O: RecordOrder = ByteOrder> {
    tmp_dir: PathBuf,
    buffer: Vec<SortRecord>,
    buffer_bytes: usize,
    chunk_size_bytes: usize,
    chunk_paths: Vec<PathBuf>,
    compression: ChunkCompression,
    tally: RecordTally,
    chunk_sink: ChunkSink<O>,
}

impl<O: RecordOrder> SortWriter<O> {
    /// Create a new sort writer. `chunk_size_bytes` is the flush threshold in
    /// payload bytes plus record sizes. A `push` can overshoot by one record,
    /// and a flush retains the record vector's capacity for reuse.
    ///
    /// PBF and ocean producers send records through [`SpillCoalescer`] and
    /// leave this writer's record buffer unused. See [`SpillCoalescer::new`]
    /// for the memory cost when several spills overlap.
    pub fn new(
        tmp_dir: &Path,
        chunk_size_bytes: usize,
        compression: ChunkCompression,
    ) -> io::Result<Self> {
        fs::create_dir_all(tmp_dir)?;
        let tmp_dir = tmp_dir.to_path_buf();
        Ok(SortWriter {
            tmp_dir: tmp_dir.clone(),
            buffer: Vec::new(),
            buffer_bytes: 0,
            chunk_size_bytes,
            chunk_paths: Vec::new(),
            compression,
            tally: RecordTally::new(),
            chunk_sink: ChunkSink::new(tmp_dir, 0, compression),
        })
    }

    /// Resume a sort writer with existing chunk files in the tmp dir.
    /// `start_chunk` is the number of chunks to keep (from a previous phase);
    /// any chunks beyond that are deleted (leftovers from a previous run).
    pub fn resume(
        tmp_dir: &Path,
        chunk_size_bytes: usize,
        start_chunk: usize,
        compression: ChunkCompression,
    ) -> Result<Self, ChunkStoreError> {
        let mut chunk_paths: Vec<PathBuf> = Vec::with_capacity(start_chunk);
        let mut by_id = chunk_files_by_id(tmp_dir)?;
        for i in 0..start_chunk {
            match by_id.get_mut(i).and_then(Option::take) {
                Some((_, path)) => chunk_paths.push(path),
                None => {
                    // The id alone does not say whether the chunk was a
                    // single-partition or a multi file, so name the id and
                    // directory rather than fabricate a filename.
                    return Err(ChunkStoreError::new(
                        ChunkStoreErrorKind::Missing,
                        format!("missing chunk file: chunk {i} in {}", tmp_dir.display()),
                    ));
                }
            }
        }

        // Validate retained headers before deleting leftovers or writing new chunks.
        let _ = SortReader::<O>::new(&chunk_paths, compression)?;

        // Delete leftover chunks from a previous run. Scan beyond gaps to
        // catch stale chunks that would otherwise contaminate a later sort.
        for (i, entry) in by_id.into_iter().enumerate() {
            if i >= start_chunk
                && let Some((_, path)) = entry
            {
                fs::remove_file(path)?;
            }
        }

        Ok(SortWriter {
            tmp_dir: tmp_dir.to_path_buf(),
            buffer: Vec::new(),
            buffer_bytes: 0,
            chunk_size_bytes,
            chunk_paths,
            compression,
            tally: RecordTally::new(),
            chunk_sink: ChunkSink::new(tmp_dir.to_path_buf(), start_chunk, compression),
        })
    }

    /// Number of chunk ids allocated so far, including retained ids from resume.
    pub fn chunk_count(&self) -> usize {
        self.chunk_sink.chunk_count()
    }

    /// Total sort records pushed (across all chunks + current buffer).
    pub fn total_records(&self) -> u64 {
        self.tally.total_records
    }

    /// Total payload bytes pushed (sum of record.data.len()).
    pub fn total_record_bytes(&self) -> u64 {
        self.tally.total_record_bytes
    }

    /// Per-layer record counts (indexed by layer id, 0..26).
    pub fn layer_records(&self) -> &[u64; crate::shortbread::Layer::count()] {
        &self.tally.layer_records
    }

    /// Per-layer payload bytes (indexed by layer id, 0..26).
    pub fn layer_bytes(&self) -> &[u64; crate::shortbread::Layer::count()] {
        &self.tally.layer_bytes
    }

    /// Per-layer-per-zoom record counts, indexed by layer then zoom.
    pub(crate) fn layer_zoom_records(&self) -> &PerLayerZoom<u64> {
        &self.tally.layer_zoom_records
    }

    /// Per-layer-per-zoom payload bytes, indexed by layer then zoom.
    pub(crate) fn layer_zoom_bytes(&self) -> &PerLayerZoom<u64> {
        &self.tally.layer_zoom_bytes
    }

    /// Add a record to the buffer. If the buffer exceeds `chunk_size_bytes`,
    /// the current buffer is sorted and flushed to a chunk file on disk.
    pub fn push(&mut self, record: SortRecord) -> io::Result<()> {
        let data_len = record.data.len();
        self.buffer_bytes += data_len + std::mem::size_of::<SortRecord>();
        self.tally.record(record.key, data_len);
        self.buffer.push(record);
        if self.buffer_bytes >= self.chunk_size_bytes {
            self.flush_chunk()?;
        }
        Ok(())
    }

    /// Clone the store-owned sink for concurrent or direct chunk producers.
    pub fn chunk_sink(&self) -> ChunkSink<O> {
        self.chunk_sink.clone()
    }

    pub(crate) fn merge_tally(&mut self, tally: &RecordTally) {
        self.tally.merge(tally);
    }

    /// Flush the in-memory buffer to a chunk file if non-empty.
    /// Call this before saving a checkpoint so `chunk_count()` is accurate.
    pub fn flush(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            self.flush_chunk()?;
        }
        Ok(())
    }

    /// Flush the remaining buffer and return a `SortReader` for the k-way
    /// merge phase.
    pub fn finish(mut self) -> Result<SortReader<O>, ChunkStoreError> {
        self.flush()?;
        SortReader::<O>::new(&self.chunk_paths, self.compression)
    }

    /// Read accessor for the temporary directory.
    pub fn tmp_dir(&self) -> &Path {
        &self.tmp_dir
    }

    /// Read accessor for the chunk size budget.
    pub fn chunk_size_bytes(&self) -> usize {
        self.chunk_size_bytes
    }

    /// Compression algorithm for chunk files.
    pub fn compression(&self) -> ChunkCompression {
        self.compression
    }

    /// Adopt chunk files written through this writer's `ChunkSink`.
    /// The sink already owns their ids, so adopting only adds them to the
    /// in-memory chunk path list and does not separately reconstruct the chunk count.
    pub fn adopt_chunk_files(&mut self, paths: Vec<PathBuf>) {
        self.chunk_paths.extend(paths);
    }

    /// Sort the in-memory buffer by the total record order and write it to disk.
    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        sort_records_total::<O>(&mut self.buffer);
        let chunk_no = self.chunk_sink.allocate_chunk_id();
        let path = write_partitioned_sort_chunk(
            &self.buffer,
            &self.tmp_dir,
            chunk_no,
            self.compression,
            O::TAG,
        )?;

        self.chunk_paths.push(path);
        self.buffer.clear();
        self.buffer_bytes = 0;
        Ok(())
    }
}

/// Write records as a sorted chunk file in the standard format.
///
/// Records are sorted in-place by key and payload, then written in the
/// sectioned chunk layout (one section per partition the keys touch, each
/// with its bucket directory). A file named for one partition must hold
/// exactly that partition's records to be admitted by a `SortReader`.
///
/// Writes to an explicit path. Store-managed producers should use `ChunkSink`
/// so chunk ids come from the owning sort writer.
#[hotpath::measure]
#[allow(clippy::cast_possible_truncation)]
pub fn write_sorted_chunk(
    records: &mut [SortRecord],
    path: &Path,
    compression: ChunkCompression,
) -> io::Result<()> {
    sort_records_total::<ByteOrder>(records);
    write_chunk_records_presorted(records, path, compression, ByteOrder::TAG)
}

/// Write arena-backed records as a sorted chunk file in the standard format.
///
/// `records` entries point into `payload`. Only this in-memory
/// staging differs from `write_sorted_chunk`; the bytes on disk are identical.
#[hotpath::measure]
#[allow(clippy::cast_possible_truncation)]
pub fn write_sorted_payload_chunk(
    records: &mut [PayloadRef],
    payload: &[u8],
    path: &Path,
    compression: ChunkCompression,
) -> io::Result<()> {
    sort_payload_records_total::<ByteOrder>(records, payload);
    write_payload_chunk_records_presorted(records, payload, path, compression, ByteOrder::TAG)
}

/// Write arena-backed records as partition-pure sorted chunk files.
///
/// The chunk store provides a shared sink to direct producers. Returned paths
/// are suitable for `SortWriter::adopt_chunk_files` on that store.
#[hotpath::measure]
pub fn write_partitioned_payload_chunks<O: RecordOrder>(
    records: &mut [PayloadRef],
    payload: &[u8],
    sink: &ChunkSink<O>,
) -> io::Result<Vec<PathBuf>> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    sort_payload_records_total::<O>(records, payload);
    let id = sink.allocate_chunk_id();
    let path = write_partitioned_payload_chunk(
        records,
        payload,
        &sink.tmp_dir,
        id,
        sink.compression,
        O::TAG,
    )?;
    Ok(vec![path])
}

// ---------------------------------------------------------------------------
// SpillCoalescer - merges many small producer flushes into big sorted chunks
// ---------------------------------------------------------------------------

/// A sealed producer page: descriptors with offsets local to `payload`.
struct Page {
    records: Vec<PayloadRef>,
    payload: Vec<u8>,
}

impl Page {
    /// Logical bytes, the quantity the spill budget charges.
    fn bytes(&self) -> usize {
        self.payload.len() + self.records.len() * std::mem::size_of::<PayloadRef>()
    }

    /// Allocated bytes, the quantity the recycling pool charges.
    fn capacity(&self) -> usize {
        self.payload.capacity() + self.records.capacity() * std::mem::size_of::<PayloadRef>()
    }
}

/// A recycled page larger than this is freed instead of pooled, so one
/// unusually large feature cannot pin its allocation for the rest of the
/// phase. Producer flush thresholds sit well below it.
const POOL_PAGE_MAX_BYTES: usize = 32 << 20;

/// Everything admission and the terminal transition decide on, under one
/// lock: an append can never be admitted after a write failure is recorded.
#[derive(Default)]
struct SpillState {
    /// The filling run.
    pages: Vec<Page>,
    /// Logical bytes of `pages`.
    bytes: usize,
    /// Empty pages with warm capacity, handed back to producers.
    pool: Vec<Page>,
    /// Allocated bytes of `pool`, capped at the budget.
    pooled: usize,
    failure: SpillFailure,
}

/// Shared accumulator between parallel record producers (way tasks, relation
/// workers, ocean folds) and the chunk directory. Producers hand over their
/// sinks by ownership: an append moves the two vectors onto the filling run
/// (no payload copy, O(1) under the lock) and gives the producer an empty
/// recycled page in return. The run that crosses `budget` is detached and
/// written as one big sorted multi-partition chunk by the appending producer,
/// outside the lock; its pages are then cleared and pooled.
///
/// Why it exists: producers flushing their own sinks straight to
/// `write_partitioned_payload_chunks` fragments the scratch. Measured on the
/// NA locations re-baseline (`6a13f306`): 2754 chunk files at 4-64 MB, each
/// splitting into up to 15442 partition sections of ~4 KB, drove 95.8 GB of
/// assemble-phase disk reads against 68.4 GB of merge bytes (readahead
/// over-fetch on tiny random reads) plus 210K major faults, regressing
/// assemble by ~35s versus pre-fragmentation baselines. Coalesced ~1 GB
/// chunks keep per-partition sections in the tens-of-KB range and the merge
/// fan-in near the pre-campaign 28-70.
///
/// A chunk write failure is terminal. Producers never see it - `append`
/// returns nothing, because a producer cannot act on a disk failure and
/// io::Error is not Clone - so the coalescer keeps the first recorded cause,
/// discards every later append, and `finish` reports it. Once any write has
/// failed, no `finish` ever returns paths again. The verdict at `finish` is
/// only sound once every producer has stopped appending: a writer still in
/// flight could fail after the check. Admission reads the verdict under the
/// same lock the failure is recorded under, so nothing is admitted after it.
pub struct SpillCoalescer<O: RecordOrder = ByteOrder> {
    state: std::sync::Mutex<SpillState>,
    budget: usize,
    sink: ChunkSink<O>,
    paths: std::sync::Mutex<Vec<PathBuf>>,
}

#[derive(Default)]
enum SpillFailure {
    #[default]
    None,
    /// The first recorded write failure, not yet reported.
    Pending(io::Error),
    /// Reported by an earlier `finish`; the coalescer stays failed.
    Reported,
}

impl<O: RecordOrder> SpillCoalescer<O> {
    /// `budget` is the per-run flush threshold in payload bytes plus
    /// `size_of::<PayloadRef>()` per record, charged on the lengths of the
    /// accepted pages. One run fills while each concurrent spill can hold a
    /// detached run until its write returns. With at most N concurrent
    /// appends and a largest append of A bytes, accepted pages account for at
    /// most `(N + 1) * budget + N * A` bytes by length. Each spill can
    /// overshoot the threshold by its triggering append, and an append still
    /// filling the run uses one of the N slots. Idle recycled pages add at
    /// most `budget` bytes of allocated capacity on top.
    ///
    /// Actual memory also includes spare capacity of live pages, the
    /// producers' own filling pages, and per-spill scratch. A spill flattens
    /// its descriptors into one 24-byte-per-record index while the pages'
    /// descriptors stay allocated, and sorting uses a `(u64, index)` vector
    /// sized by the largest equal-key run. Each write uses a 1 MiB file
    /// buffer and partition metadata. Compression adds at most 1 MiB of
    /// serialization staging plus the codec's block buffers per write.
    pub fn new(sink: ChunkSink<O>, budget: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(SpillState::default()),
            budget,
            sink,
            paths: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SpillState> {
        // Every critical section only moves vectors and adds counts, so a
        // poisoned lock still guards consistent contents and keeps its cause.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hand one producer page over by ownership. `records` and `payload`
    /// are left empty, holding a recycled page's capacity when the pool has
    /// one. If the page trips the budget, the run is detached and written
    /// as a sorted chunk outside the lock, on this thread. Each producer that
    /// trips the threshold can write concurrently with the others; the shared
    /// store-owned sink keeps the files distinct.
    pub fn append(&self, records: &mut Vec<PayloadRef>, payload: &mut Vec<u8>) {
        if records.is_empty() {
            payload.clear();
            return;
        }
        let page = Page {
            records: std::mem::take(records),
            payload: std::mem::take(payload),
        };
        let refill = self.admit(page, true);
        if let Some(fresh) = refill {
            *records = fresh.records;
            *payload = fresh.payload;
        }
    }

    /// `append` for a producer's last page: nothing is handed back.
    pub fn seal(&self, records: Vec<PayloadRef>, payload: Vec<u8>) {
        if !records.is_empty() {
            self.admit(Page { records, payload }, false);
        }
    }

    fn admit(&self, page: Page, refill: bool) -> Option<Page> {
        let (fresh, full, rejected) = {
            let mut state = self.lock_state();
            if !matches!(state.failure, SpillFailure::None) {
                // Discarded; freed outside the lock.
                (None, None, Some(page))
            } else {
                state.bytes += page.bytes();
                state.pages.push(page);
                let fresh = if refill { state.pool.pop() } else { None };
                if let Some(fresh) = &fresh {
                    state.pooled -= fresh.capacity();
                }
                let full = (state.bytes >= self.budget).then(|| {
                    state.bytes = 0;
                    std::mem::take(&mut state.pages)
                });
                (fresh, full, None)
            }
        };
        drop(rejected);
        if let Some(full) = full {
            self.write(full);
        }
        fresh
    }

    fn write(&self, mut pages: Vec<Page>) {
        if pages.is_empty() {
            return;
        }
        match self.write_pages(&mut pages) {
            Ok(path) => self
                .paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(path),
            Err(err) => {
                let mut state = self.lock_state();
                if matches!(state.failure, SpillFailure::None) {
                    state.failure = SpillFailure::Pending(err);
                }
            }
        }
        self.recycle(pages);
    }

    /// Flatten the run's descriptors onto page-local references, sort them
    /// into the total record order and write one chunk. The record order is
    /// total, so the chunk bytes depend on the run's records, not on how they
    /// were split into pages.
    #[hotpath::measure]
    fn write_pages(&self, pages: &mut [Page]) -> io::Result<PathBuf> {
        let count: usize = pages.iter().map(|page| page.records.len()).sum();
        chunk_u32(count, "record count")?;
        let mut refs = Vec::with_capacity(count);
        for (index, page) in pages.iter().enumerate() {
            let page_no = chunk_u32(index, "page index")?;
            for record in &page.records {
                if record
                    .offset
                    .checked_add(record.len)
                    .is_none_or(|end| end > page.payload.len())
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "sort record range lies outside its page",
                    ));
                }
                refs.push(PageRef {
                    key: record.key,
                    offset: record.offset,
                    page: page_no,
                    len: chunk_u32(record.len, "payload length")?,
                });
            }
        }
        let payloads: Vec<Vec<u8>> = pages
            .iter_mut()
            .map(|page| {
                page.records.clear();
                std::mem::take(&mut page.payload)
            })
            .collect();
        sort_indirect_records_total::<O, _>(&mut refs, |r| r.key, |r| r.bytes(&payloads));
        let id = self.sink.allocate_chunk_id();
        let written = write_partitioned_records(
            &PagedSource(&refs, &payloads),
            &self.sink.tmp_dir,
            id,
            self.sink.compression,
            O::TAG,
        );
        for (page, payload) in pages.iter_mut().zip(payloads) {
            page.payload = payload;
        }
        written
    }

    /// Clear written pages and pool the ones that fit, freeing the rest
    /// outside the lock.
    fn recycle(&self, pages: Vec<Page>) {
        let mut rejected = Vec::new();
        {
            let mut state = self.lock_state();
            for mut page in pages {
                page.records.clear();
                page.payload.clear();
                let capacity = page.capacity();
                if capacity <= POOL_PAGE_MAX_BYTES && state.pooled + capacity <= self.budget {
                    state.pooled += capacity;
                    state.pool.push(page);
                } else {
                    rejected.push(page);
                }
            }
        }
        drop(rejected);
    }

    /// Write any residual buffered records and return every chunk path this
    /// coalescer produced, ready for `SortWriter::adopt_chunk_files`. The
    /// coalescer is drained but reusable (a later phase may keep appending;
    /// call `finish` again for the new paths) until a write fails.
    ///
    /// Call only once every producer has stopped appending, and from one
    /// thread at a time: a second concurrent `finish` could read the verdict
    /// before the first one's residual write fails. Returns the first
    /// recorded write failure instead of paths; a later call on a failed
    /// coalescer reports that it already failed.
    pub fn finish(&self) -> io::Result<Vec<PathBuf>> {
        let (residual, failed) = {
            let mut state = self.lock_state();
            state.bytes = 0;
            (
                std::mem::take(&mut state.pages),
                !matches!(state.failure, SpillFailure::None),
            )
        };
        // The residual write is the most ordinary failure, so it runs before
        // the verdict is read; a run already failed writes nothing more.
        if failed {
            drop(residual);
        } else {
            self.write(residual);
        }
        let paths = std::mem::take(
            &mut *self
                .paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let (verdict, pool) = {
            let mut state = self.lock_state();
            state.pooled = 0;
            let verdict = match state.failure {
                SpillFailure::None => SpillFailure::None,
                _ => std::mem::replace(&mut state.failure, SpillFailure::Reported),
            };
            (verdict, std::mem::take(&mut state.pool))
        };
        drop(pool);
        match verdict {
            SpillFailure::None => Ok(paths),
            SpillFailure::Pending(err) => Err(err),
            SpillFailure::Reported => Err(io::Error::other(
                "sort chunk writes already failed in an earlier phase",
            )),
        }
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    fn chunk_path_for_id(dir: &Path, id: usize) -> Option<PathBuf> {
        chunk_files_by_id(dir)
            .expect("sort test operation")
            .get(id)
            .and_then(Option::as_ref)
            .map(|(_, path)| path.clone())
    }

    #[test]
    fn resume_keeps_checkpoint_chunks_and_deletes_leftovers() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Write checkpoint chunks and stale chunks to disk.
        let mut writer = SortWriter::<ByteOrder>::new(dir.path(), 120, ChunkCompression::None)
            .expect("sort test operation");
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
        let resumed = SortWriter::<ByteOrder>::resume(dir.path(), 120, 2, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(resumed.chunk_count(), 2);

        // Chunk id 2 should have been deleted as stale leftover.
        assert!(chunk_path_for_id(dir.path(), 2).is_none());
        // checkpoint chunks must still exist.
        assert!(chunk_path_for_id(dir.path(), 0).is_some());
        assert!(chunk_path_for_id(dir.path(), 1).is_some());
    }

    #[test]
    fn resume_rejects_missing_checkpoint_chunk() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Create two chunks, then remove chunk_0001 to simulate corrupted checkpoint state.
        let mut writer = SortWriter::<ByteOrder>::new(dir.path(), 120, ChunkCompression::None)
            .expect("sort test operation");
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

        let err = SortWriter::<ByteOrder>::resume(dir.path(), 120, 2, ChunkCompression::None)
            .err()
            .expect("resume should fail");
        assert_eq!(err.kind(), ChunkStoreErrorKind::Missing);
        assert!(err.to_string().contains("missing chunk file"));
    }

    #[test]
    fn resume_on_empty_directory_produces_no_partitions() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let writer = SortWriter::<ByteOrder>::resume(dir.path(), 1024, 0, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(writer.chunk_count(), 0);
        let mut reader = writer.finish().expect("sort test operation");
        assert!(reader.take_partitions().is_empty());
    }

    #[test]
    fn resume_from_zero_prunes_stale_chunks_and_restarts_at_zero() {
        let dir = tempfile::tempdir().expect("create tempdir");

        // Seed stale chunks from a previous interrupted run.
        let mut seeded = SortWriter::<ByteOrder>::new(dir.path(), 120, ChunkCompression::None)
            .expect("sort test operation");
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
        let mut resumed =
            SortWriter::<ByteOrder>::resume(dir.path(), 120, 0, ChunkCompression::None)
                .expect("sort test operation");
        assert_eq!(resumed.chunk_count(), 0);
        assert!(chunk_path_for_id(dir.path(), 0).is_none());
        assert!(chunk_path_for_id(dir.path(), 1).is_none());

        // New writes should restart at chunk id zero.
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
    fn resume_preserves_leftovers_when_retained_headers_are_invalid() {
        let dir = tempfile::Builder::new()
            .prefix("resume-headers")
            .tempdir_in(".")
            .expect("test directory");
        let retained = multi_chunk_path(dir.path(), 0);
        let leftover = multi_chunk_path(dir.path(), 1);
        fs::write(&retained, b"ELVGKBL1").expect("write retained magic");
        fs::write(&leftover, b"leftover").expect("write leftover");
        let error = SortWriter::<ByteOrder>::resume(dir.path(), 1024, 1, ChunkCompression::None)
            .err()
            .expect("compression mismatch");
        assert_eq!(error.kind(), ChunkStoreErrorKind::CompressionMismatch);
        assert!(leftover.exists());
        fs::write(&retained, b"short").expect("truncate retained chunk");
        let error = SortWriter::<ByteOrder>::resume(dir.path(), 1024, 1, ChunkCompression::None)
            .err()
            .expect("corrupt retained header");
        assert_eq!(error.kind(), ChunkStoreErrorKind::Corrupt);
        assert!(leftover.exists());
    }
}

#[cfg(test)]
mod spill_tests {
    use super::*;

    #[test]
    fn a_failed_chunk_write_is_reported_and_terminal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let chunks = dir.path().join("chunks");
        let writer =
            SortWriter::<ByteOrder>::new(&chunks, 1 << 20, ChunkCompression::None).expect("writer");
        let spill = SpillCoalescer::new(writer.chunk_sink(), 1);
        // The chunk directory is gone, so the budget-tripping write fails.
        fs::remove_dir_all(&chunks).expect("remove chunk dir");
        let record = PayloadRef {
            key: SortKey::tile_start(1),
            offset: 0,
            len: 4,
        };
        let (mut records, mut payload) = (vec![record], b"abcd".to_vec());
        spill.append(&mut records, &mut payload);
        assert!(records.is_empty() && payload.is_empty());
        let err = spill.finish().expect_err("the write failure is reported");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        // Appends after the failure are discarded, and the coalescer never
        // reports success again, even once the directory is back.
        fs::create_dir_all(&chunks).expect("recreate chunk dir");
        spill.seal(vec![record], b"abcd".to_vec());
        assert!(spill.finish().is_err());
    }

    #[test]
    fn page_split_does_not_change_chunk_bytes() {
        // Same records, one page versus many pages: identical chunk files.
        let records: Vec<(u64, Vec<u8>)> = (0u64..200)
            .map(|i| {
                (
                    (i * 7919) % 13,
                    (i % 5).to_le_bytes().repeat(1 + (i % 3) as usize),
                )
            })
            .collect();
        let mut files = Vec::new();
        for pages in [1usize, 7] {
            let dir = tempfile::tempdir().expect("tempdir");
            let writer = SortWriter::<ByteOrder>::new(dir.path(), 1 << 20, ChunkCompression::None)
                .expect("writer");
            let spill = SpillCoalescer::new(writer.chunk_sink(), 1 << 30);
            for page in records.chunks(records.len().div_ceil(pages)) {
                let mut refs = Vec::new();
                let mut payload = Vec::new();
                for (key, data) in page {
                    refs.push(PayloadRef {
                        key: SortKey::tile_start(*key),
                        offset: payload.len(),
                        len: data.len(),
                    });
                    payload.extend_from_slice(data);
                }
                spill.append(&mut refs, &mut payload);
            }
            let paths = spill.finish().expect("finish");
            assert_eq!(paths.len(), 1);
            files.push(fs::read(&paths[0]).expect("read chunk"));
        }
        assert_eq!(files[0], files[1]);
    }
}
