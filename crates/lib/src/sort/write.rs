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
        SortReader::<O>::validate(&chunk_paths, compression)?;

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

/// One coalescer spill, sorted and written on `lanes` lanes. One lane is
/// `write_partitioned_payload_chunks`; more produce the same chunk bytes.
#[hotpath::measure]
fn write_spill<O: RecordOrder>(
    buf: CoalesceBuf,
    sink: &ChunkSink<O>,
    lanes: usize,
) -> io::Result<Vec<PathBuf>> {
    let CoalesceBuf {
        mut records,
        payload,
    } = buf;
    if lanes <= 1 {
        return write_partitioned_payload_chunks(&mut records, &payload, sink);
    }
    let records = super::lanes::sort_payload_records_lanes::<O>(records, &payload, lanes);
    let id = sink.allocate_chunk_id();
    let path = write_partitioned_payload_chunk_lanes(
        &records,
        &payload,
        &sink.tmp_dir,
        id,
        sink.compression,
        O::TAG,
        lanes,
    )?;
    Ok(vec![path])
}

// ---------------------------------------------------------------------------
// SpillCoalescer - merges many small producer flushes into big sorted chunks
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CoalesceBuf {
    records: Vec<PayloadRef>,
    payload: Vec<u8>,
}

impl CoalesceBuf {
    fn bytes(&self) -> usize {
        self.payload.len() + self.records.len() * std::mem::size_of::<PayloadRef>()
    }
}

/// Shared accumulator between parallel record producers (way tasks, relation
/// workers, ocean folds) and the chunk directory. Producers bulk-append their
/// small sinks (a memcpy under a mutex); the coalescer writes one big sorted
/// multi-partition chunk per `budget` bytes, outside the lock.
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
/// flight could fail after the check.
pub struct SpillCoalescer<O: RecordOrder = ByteOrder> {
    buf: std::sync::Mutex<CoalesceBuf>,
    budget: usize,
    sink: ChunkSink<O>,
    paths: std::sync::Mutex<Vec<PathBuf>>,
    /// Fast discard hint for `append`; `failure` decides the verdict.
    failed: std::sync::atomic::AtomicBool,
    failure: std::sync::Mutex<SpillFailure>,
    /// Most lanes one spill may run on, its producer included.
    max_lanes: usize,
    /// Helper threads not currently lent to a spill.
    helpers: super::lanes::HelperSlots,
    /// Set while the caller's main input read runs; see
    /// [`Self::with_read_phase`].
    reading: std::sync::atomic::AtomicBool,
    /// Most lanes one spill that starts while `reading` may run on; resolved
    /// against `max_lanes` at the spill.
    read_lanes: usize,
    /// Per-spill accounting, by read state at spill start (0 during the read,
    /// 1 after). Only a caller that reports it pays for it.
    stats: Option<[SpillCounters; 2]>,
}

/// Running totals behind [`SpillStats`].
#[derive(Default)]
struct SpillCounters {
    spills: std::sync::atomic::AtomicU64,
    helpers_wanted: std::sync::atomic::AtomicU64,
    helpers_granted: std::sync::atomic::AtomicU64,
    spills_denied: std::sync::atomic::AtomicU64,
    spill_ns: std::sync::atomic::AtomicU64,
}

impl SpillCounters {
    fn snapshot(&self) -> SpillStats {
        use std::sync::atomic::Ordering::Relaxed;
        SpillStats {
            spills: self.spills.load(Relaxed),
            helpers_wanted: self.helpers_wanted.load(Relaxed),
            helpers_granted: self.helpers_granted.load(Relaxed),
            spills_denied: self.spills_denied.load(Relaxed),
            spill_ns: self.spill_ns.load(Relaxed),
        }
    }
}

/// Spills of one coalescer that started in one read state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SpillStats {
    /// Non-empty buffers written, the residual at `finish` included.
    pub(crate) spills: u64,
    /// Helper threads asked for, after the lane cap of the read state.
    pub(crate) helpers_wanted: u64,
    /// Helper slots granted. A helper whose spawn fails runs its lane on the
    /// producer, so this can exceed the threads that actually helped.
    pub(crate) helpers_granted: u64,
    /// Spills that asked for helpers and were granted none.
    pub(crate) spills_denied: u64,
    /// Summed elapsed time of the sort, write and helper joins. Spills
    /// overlap, so this is neither CPU time nor phase wall.
    pub(crate) spill_ns: u64,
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
    /// `budget` is the per-buffer flush threshold in payload bytes plus
    /// `size_of::<PayloadRef>()` per record. One buffer fills while each
    /// concurrent spill can hold a detached buffer until its write returns.
    /// With at most N concurrent appends and a largest append of A bytes,
    /// those buffers account for at most `(N + 1) * budget + N * A` bytes by
    /// length. Each spill can overshoot the threshold by its triggering
    /// append, and an append still filling the buffer uses one of the N slots.
    ///
    /// Actual memory also includes spare vector capacity, the producer
    /// buffers copied by `append`, and per-spill scratch. Sorting arena
    /// records uses a `(u64, PayloadRef)` vector sized by the largest
    /// equal-key run, per lane. Each write uses a 1 MiB file buffer per lane
    /// and partition metadata. A spill on more than one lane also holds a
    /// second descriptor vector (`size_of::<PayloadRef>()` per record) while
    /// it scatters records into lane ranges. Compression adds at most 1 MiB
    /// of serialization staging plus the codec's block buffers per write.
    ///
    /// A new coalescer writes each spill on its producer alone; see
    /// [`Self::with_write_lanes`].
    pub fn new(sink: ChunkSink<O>, budget: usize) -> Self {
        Self {
            buf: std::sync::Mutex::new(CoalesceBuf::default()),
            budget,
            sink,
            paths: std::sync::Mutex::new(Vec::new()),
            failed: std::sync::atomic::AtomicBool::new(false),
            failure: std::sync::Mutex::new(SpillFailure::None),
            max_lanes: 1,
            helpers: super::lanes::HelperSlots::new(0),
            reading: std::sync::atomic::AtomicBool::new(false),
            read_lanes: usize::MAX,
            stats: None,
        }
    }

    /// Mark the caller's main input read as running until [`Self::end_read`],
    /// cap spills that start during it at `read_lanes` lanes (producer
    /// included; 1 runs them on the producer alone), and keep [`SpillStats`]
    /// per read state. The helper pool stays sized by
    /// [`Self::with_write_lanes`], so spills after the read get it whole.
    ///
    /// This exists to price mid-read helpers on a CPU-saturated read: phase12
    /// sets it from `ELIVAGAR_PHASE12_READ_SPILL_LANES`.
    #[must_use]
    pub(crate) fn with_read_phase(mut self, read_lanes: usize) -> Self {
        self.reading = std::sync::atomic::AtomicBool::new(true);
        self.read_lanes = read_lanes.max(1);
        self.stats = Some(Default::default());
        self
    }

    /// The main read is over. A spill that sampled the read state before this
    /// keeps its read cap and is counted as a read spill.
    pub(crate) fn end_read(&self) {
        self.reading
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Spill accounting during and after the read, if
    /// [`Self::with_read_phase`] asked for it. Read once every producer has
    /// stopped and `finish` has returned.
    pub(crate) fn spill_stats(&self) -> Option<[SpillStats; 2]> {
        self.stats
            .as_ref()
            .map(|[read, after]| [read.snapshot(), after.snapshot()])
    }

    /// Let a spill sort and write on up to `lanes` threads: its producer
    /// plus helper OS threads, `lanes - 1` of which this coalescer lends in
    /// total across concurrent spills. A spill claims whatever helpers are
    /// free and never waits for more, so with none free it runs on its
    /// producer alone. Chunk bytes do not depend on the lane count.
    #[must_use]
    pub fn with_write_lanes(mut self, lanes: usize) -> Self {
        self.max_lanes = lanes.max(1);
        self.helpers = super::lanes::HelperSlots::new(self.max_lanes - 1);
        self
    }

    fn lock_failure(&self) -> std::sync::MutexGuard<'_, SpillFailure> {
        // Only ever assigned under the lock; poisoning cannot lose a cause.
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record_failure(&self, err: io::Error) {
        // Cause first, then the hint, both under the lock: an observer of
        // the hint always finds the cause.
        let mut failure = self.lock_failure();
        if matches!(*failure, SpillFailure::None) {
            *failure = SpillFailure::Pending(err);
        }
        self.failed
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Bulk-append one producer sink. Record offsets are rebased onto the
    /// shared payload. If the append trips the budget, the full buffer is
    /// swapped out and written as a sorted chunk outside the lock, by this
    /// producer plus whatever helper lanes are free; handing it to a
    /// dedicated writer thread instead was weighed and refused (see
    /// `sort/lanes.rs`). Each producer that trips the threshold can write
    /// concurrently with the others. The shared store-owned sink keeps the
    /// files distinct.
    ///
    /// The copy under the lock is deliberate, measured against handing the
    /// producer vectors over by ownership (2026-11-29, denmark locations,
    /// best of 3). The paged variant flattened page-local descriptors at
    /// spill time and pooled written pages back to producers. It removed the
    /// 1.26 s of summed thread time this function showed under hotpath
    /// across 1089 calls, yet ran 6999 ms against the copying parent's 6829
    /// and 6866 ms: phase12 3876 to 4003 ms, each 1 GiB chunk write 532 to
    /// 588 ms, anon after phase12 1.16 to 1.78 GB. Removing the copy did not
    /// shorten the phase, which is read and way bound; revisit only where
    /// append contention demonstrably starves producers. Pages would also
    /// pay if a tile-bucket store removed the spill sort and the merge, and
    /// that store is refused too (see the note above `PartitionMergeReader`
    /// in `sort/merge.rs`).
    pub fn append(&self, records: &[PayloadRef], payload: &[u8]) {
        if records.is_empty() {
            return;
        }
        let full = {
            let mut buf = self.buf.lock().expect("spill coalescer lock");
            // Read under the buffer lock: an append that races a failing
            // write is either ordered before the failure or discarded, and
            // `finish` writes no residual once a failure is recorded.
            if self.failed.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let base = buf.payload.len();
            buf.payload.extend_from_slice(payload);
            buf.records.extend(records.iter().map(|&r| PayloadRef {
                offset: r.offset + base,
                ..r
            }));
            if buf.bytes() >= self.budget {
                Some(std::mem::take(&mut *buf))
            } else {
                None
            }
        };
        if let Some(full) = full {
            self.write(full);
        }
    }

    /// Sort and write one detached buffer on the calling producer plus any
    /// helpers free right now. The claim outlives the lanes' thread scopes.
    fn write(&self, buf: CoalesceBuf) {
        if buf.records.is_empty() {
            return;
        }
        // One load decides both the cap and the bucket; relaxed is enough,
        // the flag publishes nothing else.
        let reading = self.reading.load(std::sync::atomic::Ordering::Relaxed);
        let cap = if reading {
            self.read_lanes.min(self.max_lanes)
        } else {
            self.max_lanes
        };
        let want = super::lanes::lane_target(buf.records.len(), cap);
        let claim = self.helpers.claim(want - 1);
        let granted = claim.count();
        let started = self.stats.as_ref().map(|_| std::time::Instant::now());
        let result = write_spill(buf, &self.sink, 1 + granted);
        let elapsed = started.map(|started| started.elapsed());
        drop(claim);
        if let (Some(stats), Some(elapsed)) = (&self.stats, elapsed) {
            use std::sync::atomic::Ordering::Relaxed;
            let s = &stats[usize::from(!reading)];
            s.spills.fetch_add(1, Relaxed);
            let to_u64 = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
            s.helpers_wanted.fetch_add(to_u64(want - 1), Relaxed);
            s.helpers_granted.fetch_add(to_u64(granted), Relaxed);
            if want > 1 && granted == 0 {
                s.spills_denied.fetch_add(1, Relaxed);
            }
            let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
            s.spill_ns.fetch_add(ns, Relaxed);
        }
        match result {
            Ok(paths) => self
                .paths
                .lock()
                .expect("spill coalescer paths lock")
                .extend(paths),
            Err(err) => self.record_failure(err),
        }
    }

    /// Write any residual buffered records and return every chunk path this
    /// coalescer produced, ready for `SortWriter::adopt_chunk_files`. The
    /// coalescer is drained but reusable (a later phase may keep appending;
    /// call `finish` again for the new paths) until a write fails.
    ///
    /// Call only once every producer has stopped appending. Returns the first
    /// recorded write failure instead of paths; a later call on a failed
    /// coalescer reports that it already failed.
    pub fn finish(&self) -> io::Result<Vec<PathBuf>> {
        // Both critical sections only move or extend vectors, so a poisoned
        // lock still guards consistent contents.
        let residual = std::mem::take(
            &mut *self
                .buf
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // The residual write is the most ordinary failure, so it runs before
        // the verdict is read; a coalescer that already failed writes no more.
        if !self.failed.load(std::sync::atomic::Ordering::Acquire) {
            self.write(residual);
        }
        let paths = std::mem::take(
            &mut *self
                .paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut failure = self.lock_failure();
        match std::mem::replace(&mut *failure, SpillFailure::Reported) {
            SpillFailure::None => {
                *failure = SpillFailure::None;
                Ok(paths)
            }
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
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "resume_keeps_checkpoint_chunks_and_deletes_leftovers",
        );

        // Write checkpoint chunks and stale chunks to disk.
        let mut writer = SortWriter::<ByteOrder>::new(&dir, 120, ChunkCompression::None)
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
        let resumed = SortWriter::<ByteOrder>::resume(&dir, 120, 2, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(resumed.chunk_count(), 2);

        // Chunk id 2 should have been deleted as stale leftover.
        assert!(chunk_path_for_id(&dir, 2).is_none());
        // checkpoint chunks must still exist.
        assert!(chunk_path_for_id(&dir, 0).is_some());
        assert!(chunk_path_for_id(&dir, 1).is_some());
    }

    #[test]
    fn resume_rejects_missing_checkpoint_chunk() {
        let dir = crate::SCRATCH.dir(module_path!(), "resume_rejects_missing_checkpoint_chunk");

        // Create two chunks, then remove chunk_0001 to simulate corrupted checkpoint state.
        let mut writer = SortWriter::<ByteOrder>::new(&dir, 120, ChunkCompression::None)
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
        let missing_path = chunk_path_for_id(&dir, 1).expect("chunk 1 exists");
        std::fs::remove_file(missing_path).expect("sort test operation");

        let err = SortWriter::<ByteOrder>::resume(&dir, 120, 2, ChunkCompression::None)
            .err()
            .expect("resume should fail");
        assert_eq!(err.kind(), ChunkStoreErrorKind::Missing);
        assert!(err.to_string().contains("missing chunk file"));
    }

    #[test]
    fn resume_on_empty_directory_produces_no_partitions() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "resume_on_empty_directory_produces_no_partitions",
        );
        let writer = SortWriter::<ByteOrder>::resume(&dir, 1024, 0, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(writer.chunk_count(), 0);
        let mut reader = writer.finish().expect("sort test operation");
        assert!(reader.take_partitions().is_empty());
    }

    #[test]
    fn resume_from_zero_prunes_stale_chunks_and_restarts_at_zero() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "resume_from_zero_prunes_stale_chunks_and_restarts_at_zero",
        );

        // Seed stale chunks from a previous interrupted run.
        let mut seeded = SortWriter::<ByteOrder>::new(&dir, 120, ChunkCompression::None)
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
        assert!(chunk_path_for_id(&dir, 0).is_some());

        // Empty-checkpoint resume should prune all stale chunks and start clean.
        let mut resumed = SortWriter::<ByteOrder>::resume(&dir, 120, 0, ChunkCompression::None)
            .expect("sort test operation");
        assert_eq!(resumed.chunk_count(), 0);
        assert!(chunk_path_for_id(&dir, 0).is_none());
        assert!(chunk_path_for_id(&dir, 1).is_none());

        // New writes should restart at chunk id zero.
        resumed
            .push(SortRecord {
                key: SortKey::from_raw(7),
                data: Box::from(7u64.to_le_bytes().as_slice()),
            })
            .expect("sort test operation");
        resumed.flush().expect("sort test operation");
        assert!(chunk_path_for_id(&dir, 0).is_some());
    }

    #[test]
    fn resume_preserves_leftovers_when_retained_headers_are_invalid() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "resume_preserves_leftovers_when_retained_headers_are_invalid",
        );
        let retained = multi_chunk_path(&dir, 0);
        let leftover = multi_chunk_path(&dir, 1);
        fs::write(&retained, b"ELVGKBL1").expect("write retained magic");
        fs::write(&leftover, b"leftover").expect("write leftover");
        let error = SortWriter::<ByteOrder>::resume(&dir, 1024, 1, ChunkCompression::None)
            .err()
            .expect("compression mismatch");
        assert_eq!(error.kind(), ChunkStoreErrorKind::CompressionMismatch);
        assert!(leftover.exists());
        fs::write(&retained, b"short").expect("truncate retained chunk");
        let error = SortWriter::<ByteOrder>::resume(&dir, 1024, 1, ChunkCompression::None)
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
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_failed_chunk_write_is_reported_and_terminal",
        );
        let chunks = dir.join("chunks");
        let writer =
            SortWriter::<ByteOrder>::new(&chunks, 1 << 20, ChunkCompression::None).expect("writer");
        let spill = SpillCoalescer::new(writer.chunk_sink(), 1);
        // The chunk directory is gone, so the budget-tripping write fails.
        fs::remove_dir_all(&chunks).expect("remove chunk dir");
        let record = [PayloadRef {
            key: SortKey::tile_start(1),
            offset: 0,
            len: 4,
        }];
        spill.append(&record, b"abcd");
        let err = spill.finish().expect_err("the write failure is reported");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        // Appends after the failure are discarded, and the coalescer never
        // reports success again, even once the directory is back.
        fs::create_dir_all(&chunks).expect("recreate chunk dir");
        spill.append(&record, b"abcd");
        assert!(spill.finish().is_err());
    }

    /// Two records in two partitions, so a chunk of them is a multi-section
    /// file named by `multi_chunk_path`.
    fn two_partition_records(bytes: usize) -> (Vec<PayloadRef>, Vec<u8>) {
        let payload = vec![0x3cu8; 2 * bytes];
        let mut records: Vec<PayloadRef> = [
            crate::tiling::TileId::at(14, 16_000, 16_000),
            crate::tiling::TileId::at(14, 3, 5),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, tile)| PayloadRef {
            key: SortKey::new(tile, crate::shortbread::Layer::Ocean, 0),
            offset: i * bytes,
            len: bytes,
        })
        .collect();
        records.sort_by_key(|record| record.key.raw());
        (records, payload)
    }

    /// The residual write inside `finish` fails after an earlier spill
    /// succeeded: `finish` returns the write's own error, drops the earlier
    /// path rather than publishing it, and the coalescer stays failed.
    /// Where inside the chunk writer the error arises does not matter here;
    /// `format.rs` tests that a failing final flush is the writer's error.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_residual_write_publishes_no_chunk() {
        let dir = crate::SCRATCH.dir(module_path!(), "a_failed_residual_write_publishes_no_chunk");
        let writer =
            SortWriter::<ByteOrder>::new(&dir, 1 << 20, ChunkCompression::None).expect("writer");
        let spill = SpillCoalescer::new(writer.chunk_sink(), 4096);
        let (big, big_payload) = two_partition_records(4096);
        spill.append(&big, &big_payload);
        assert_eq!(spill.sink.chunk_count(), 1);
        assert_eq!(spill.paths.lock().expect("paths").len(), 1);

        let (small, small_payload) = two_partition_records(8);
        spill.append(&small, &small_payload);
        assert_eq!(
            spill.sink.chunk_count(),
            1,
            "the small append stays buffered"
        );
        assert!(!spill.failed.load(std::sync::atomic::Ordering::Acquire));

        // The residual is chunk 1; its file is the full device.
        let residual = multi_chunk_path(&dir, 1);
        std::os::unix::fs::symlink("/dev/full", &residual).expect("symlink");
        let err = spill.finish().expect_err("the residual write fails");
        assert_eq!(err.raw_os_error(), Some(28), "{err}");
        assert!(spill.paths.lock().expect("paths").is_empty());
        assert_eq!(spill.sink.chunk_count(), 2);

        // With the fault gone, an append that would trip the budget is
        // discarded, and the next finish reports the earlier failure.
        fs::remove_file(&residual).expect("remove symlink");
        spill.append(&big, &big_payload);
        assert_eq!(spill.sink.chunk_count(), 2, "no write after the failure");
        let err = spill.finish().expect_err("still failed");
        assert!(err.to_string().contains("already failed"), "{err}");
    }

    /// One spill of many partitions, with key ties, through `lanes` lanes.
    #[allow(clippy::cast_possible_truncation)]
    fn spill_bytes(dir: &std::path::Path, compression: ChunkCompression, lanes: usize) -> Vec<u8> {
        let dir = dir.join(format!("{compression:?}-{lanes}"));
        let writer = SortWriter::<FeatureOrder>::new(&dir, 1 << 20, compression).expect("writer");
        let spill = SpillCoalescer::<FeatureOrder>::new(writer.chunk_sink(), usize::MAX)
            .with_write_lanes(lanes);
        let n = super::super::lanes::MIN_RECORDS_PER_LANE * 8 + 17;
        let mut records = Vec::with_capacity(n);
        let mut payload = Vec::new();
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for i in 0..n {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // A few hundred tiles across several z7 partitions, so most
            // keys tie and sections and buckets are many.
            let tile = crate::tiling::TileId::at(
                14,
                ((state % 2048) as u32 & !0x3f) | ((state >> 40) as u32 % 3),
                ((state >> 11) % 512) as u32 & !0x3f,
            );
            let key = SortKey::new(tile, crate::shortbread::Layer::Ocean, (i % 2) as u16);
            let offset = payload.len();
            payload.extend_from_slice(&(state >> 23).to_le_bytes());
            payload.extend(std::iter::repeat_n((i % 7) as u8, i % 9));
            records.push(PayloadRef {
                key,
                offset,
                len: payload.len() - offset,
            });
        }
        // One record larger than a lane's staging buffer.
        let offset = payload.len();
        payload.extend(std::iter::repeat_n(0xa5u8, (1 << 20) + 300));
        records.push(PayloadRef {
            key: records[n / 2].key,
            offset,
            len: payload.len() - offset,
        });
        spill.append(&records, &payload);
        let paths = spill.finish().expect("spill");
        assert_eq!(paths.len(), 1);
        fs::read(&paths[0]).expect("read chunk")
    }

    #[test]
    fn lane_count_does_not_change_chunk_bytes() {
        let dir = crate::SCRATCH.dir(module_path!(), "lane_count_does_not_change_chunk_bytes");
        for compression in [
            ChunkCompression::None,
            ChunkCompression::Lz4,
            ChunkCompression::Snappy,
        ] {
            let serial = spill_bytes(&dir, compression, 1);
            for lanes in [2, 5, 8] {
                assert!(
                    spill_bytes(&dir, compression, lanes) == serial,
                    "{compression:?} on {lanes} lanes"
                );
            }
        }
    }

    /// A spill that starts during the read takes the read cap and lands in
    /// the read bucket; after `end_read` the whole helper pool is back.
    #[test]
    fn read_phase_caps_lanes_and_buckets_spills() {
        let dir = crate::SCRATCH.dir(module_path!(), "read_phase_caps_lanes_and_buckets_spills");
        let writer =
            SortWriter::<ByteOrder>::new(&dir, 1 << 20, ChunkCompression::None).expect("writer");
        let n = super::super::lanes::MIN_RECORDS_PER_LANE * 8;
        // Builders in reverse of phase12's order, and a budget the read
        // append trips, so the producer-triggered path is the one capped.
        let spill = SpillCoalescer::<ByteOrder>::new(writer.chunk_sink(), n)
            .with_read_phase(1)
            .with_write_lanes(4);
        let payload = vec![7u8; n];
        let records: Vec<PayloadRef> = (0..n)
            .map(|i| PayloadRef {
                key: SortKey::from_raw(u64::try_from(i % 997).expect("small")),
                offset: i,
                len: 1,
            })
            .collect();
        spill.append(&records, &payload);
        assert_eq!(spill.finish().expect("read spill").len(), 1);
        spill.end_read();
        spill.append(&records, &payload);
        assert_eq!(spill.finish().expect("after spill").len(), 1);
        let [read, after] = spill.spill_stats().expect("stats requested");
        assert_eq!(
            (
                read.spills,
                read.helpers_wanted,
                read.helpers_granted,
                read.spills_denied
            ),
            (1, 0, 0, 0)
        );
        assert_eq!(
            (
                after.spills,
                after.helpers_wanted,
                after.helpers_granted,
                after.spills_denied
            ),
            (1, 3, 3, 0)
        );
        assert!(read.spill_ns > 0 && after.spill_ns > 0);
        let plain = SpillCoalescer::<ByteOrder>::new(writer.chunk_sink(), usize::MAX);
        assert!(plain.spill_stats().is_none());
    }
}
