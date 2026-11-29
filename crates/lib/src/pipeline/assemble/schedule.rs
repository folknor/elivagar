//! Partition scheduling: the union of sort partitions and artifact-only
//! ranges, hot-partition pieces, the claim budget, each partition's reader
//! and encoder pair, and the ordered writer that drains them.

use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex, PoisonError, mpsc};

use crate::archive::PmtilesWriter;
use crate::shortbread::Layer;
use crate::sort::{self, FeatureOrder};
use crate::telemetry::{WAIT, wait_span};
use crate::tiling::TileId;

use super::super::{PipelineError, TileContract};
use super::artifact::{
    ArtifactCursor, ArtifactPartitionCtx, artifact_run_copy_items, plan_artifact_items,
};
use super::encode::encode_partition_batch;
use super::report::WriteTally;
use super::{EncodedTile, PartitionItem, RawBatch};

/// Partition scheduling is the union of ordinary sort sources and durable
/// ocean-only ranges. The latter deliberately avoids creating an empty merge
/// heap for copy-only work. Hot sort partitions are replaced by consecutive
/// `SortPiece` entries (contiguous tile-id sub-ranges of one partition), so
/// the ordered writer sees them as ordinary extra order slots and drains
/// tiles in the same global Hilbert order as an unsplit run.
enum UnionPartition<'a> {
    Sort(&'a sort::SortPartition<FeatureOrder>),
    SortPiece(SortPiece),
    ArtifactOnly { start: u64, end: u64 },
}

struct SortPiece {
    start_tile: u64,
    end_tile: u64,
    sources: Vec<sort::SortSourceSlice>,
}

/// The layer of a record read back from a chunk. Chunk keys are not
/// validated when decoded, so a corrupt or foreign layer byte is refused
/// here, where the record enters a tile, and never reaches an encoder.
fn record_layer(key: sort::SortKey) -> Result<Layer, PipelineError> {
    key.layer().ok_or_else(|| {
        let (z, x, y) = key.tile().coord();
        // Read back from a chunk on disk: not proof of a program fault.
        PipelineError::failed(format!(
            "corrupt or foreign sort record has unknown layer id {} in tile {z}/{x}/{y}",
            key.layer_byte()
        ))
    })
}

const MAX_PIECES: u64 = 32;
const MAX_BUCKETS: u64 = 4096;
const MAX_SOURCE_SCAN_THREADS: usize = 8;

struct SourceScan {
    positions: Vec<sort::SourcePosition>,
}

fn scan_source_buckets(
    source: &sort::SourceSeek,
    range_start: u64,
    shift: u32,
    bucket_count: usize,
) -> std::io::Result<SourceScan> {
    let mut positions = vec![sort::SourcePosition::default(); bucket_count + 1];
    let mut cursor = source.cursor()?;
    let mut filled = 0usize;
    loop {
        let record_position = cursor.position();
        let Some((key, _data_len)) = cursor.next_header_discard_payload()? else {
            break;
        };
        // The source cursor checked the exact partition range, including
        // the upper bound when the final bucket is only partly occupied.
        let tile_id = key.tile().raw();
        let bucket = usize::try_from((tile_id - range_start) >> shift)
            .map_err(|_| std::io::Error::other("piece scan bucket does not fit usize"))?;
        if bucket >= bucket_count {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "piece scan found tile id {tile_id} outside its partition range in {}",
                    source.path().display()
                ),
            ));
        }
        // Records are key-sorted, so buckets are non-decreasing; fill each
        // bucket start with the source position before its first record.
        while filled <= bucket {
            positions[filled] = record_position;
            filled += 1;
        }
    }
    let end_position = cursor.position();
    while filled <= bucket_count {
        positions[filled] = end_position;
        filled += 1;
    }
    Ok(SourceScan { positions })
}

/// Choose piece cut points as bucket indices: byte quantiles snapped to
/// bucket edges. A bucket is never split, so the fattest achievable piece is
/// bounded by the fattest bucket. Returns `None` when there is nothing to cut.
fn choose_bucket_cuts(
    bucket_bytes: &[u64],
    target_bytes: u64,
    max_pieces: u64,
) -> Option<Vec<usize>> {
    let bucket_count = bucket_bytes.len();
    let total: u64 = bucket_bytes.iter().sum();
    if total == 0 {
        return None;
    }
    let pieces_wanted = total.div_ceil(target_bytes).clamp(2, max_pieces);
    let mut cuts = vec![0usize];
    let mut acc = 0u64;
    let mut next_quantile = 1u64;
    for (bucket, &bytes) in bucket_bytes.iter().enumerate() {
        acc += bytes;
        while next_quantile < pieces_wanted
            && acc.saturating_mul(pieces_wanted) >= total.saturating_mul(next_quantile)
        {
            if bucket + 1 < bucket_count {
                cuts.push(bucket + 1);
            }
            next_quantile += 1;
        }
    }
    cuts.dedup();
    cuts.push(bucket_count);
    if cuts.len() < 3 { None } else { Some(cuts) }
}

#[allow(clippy::too_many_lines)]
fn plan_pieces<O: sort::RecordOrder>(
    partition: &sort::SortPartition<O>,
    compression: sort::ChunkCompression,
    target_bytes: u64,
) -> std::io::Result<Option<Vec<SortPiece>>> {
    let (range_start, range_end) = sort::partition_tile_range(partition.index);
    let width = range_end - range_start;
    if width < 2 || target_bytes == 0 {
        return Ok(None);
    }
    let mut shift = 0u32;
    while (width >> shift) > MAX_BUCKETS {
        shift += 1;
    }
    let bucket_count = usize::try_from((width + (1 << shift) - 1) >> shift)
        .map_err(|_| std::io::Error::other("piece bucket count does not fit usize"))?;
    let sources = partition.source_seeks(compression);
    let next_source = std::sync::atomic::AtomicUsize::new(0);
    let scans = std::thread::scope(|scope| -> std::io::Result<Vec<SourceScan>> {
        let worker_count = sources.len().min(MAX_SOURCE_SCAN_THREADS);
        let handles: Vec<_> = (0..worker_count)
            .map(|_| {
                scope.spawn(|| {
                    let mut scans = Vec::new();
                    loop {
                        let source_index = next_source.fetch_add(1, Ordering::Relaxed);
                        let Some(source) = sources.get(source_index) else {
                            break;
                        };
                        scans.push((
                            source_index,
                            scan_source_buckets(source, range_start, shift, bucket_count),
                        ));
                    }
                    scans
                })
            })
            .collect();

        let mut scans: Vec<Option<std::io::Result<SourceScan>>> =
            (0..sources.len()).map(|_| None).collect();
        for handle in handles {
            for (source_index, scan) in handle.join().expect("piece scan thread panicked") {
                scans[source_index] = Some(scan);
            }
        }
        scans
            .into_iter()
            .map(|scan| scan.expect("every piece source was scanned"))
            .collect()
    })?;

    let mut bucket_bytes = vec![0u64; bucket_count];
    for scan in &scans {
        for (bucket, bytes) in bucket_bytes.iter_mut().enumerate() {
            *bytes += scan.positions[bucket + 1].bytes - scan.positions[bucket].bytes;
        }
    }
    let Some(cuts) = choose_bucket_cuts(&bucket_bytes, target_bytes, MAX_PIECES) else {
        return Ok(None);
    };

    let mut pieces = Vec::with_capacity(cuts.len() - 1);
    for pair in cuts.windows(2) {
        let (cut_start, cut_end) = (pair[0], pair[1]);
        let start_tile = range_start + ((cut_start as u64) << shift);
        let end_tile = range_end.min(range_start + ((cut_end as u64) << shift));
        let mut piece_sources = Vec::new();
        for (source, scan) in sources.iter().zip(&scans) {
            let start = scan.positions[cut_start];
            let end = scan.positions[cut_end];
            if let Some(source_slice) = source.slice(start, end)? {
                piece_sources.push(source_slice);
            }
        }
        pieces.push(SortPiece {
            start_tile,
            end_tile,
            sources: piece_sources,
        });
    }
    Ok(Some(pieces))
}

pub(super) struct AssembleCore {
    pub(super) features_read: u64,
    pub(super) pmtiles: PmtilesWriter,
    pub(super) tally: WriteTally,
    pub(super) max_batch_bytes: usize,
    pub(super) reader_ns: u64,
    pub(super) reader_total_ns: u64,
    pub(super) partition_workers: usize,
    pub(super) partition_count: usize,
}

pub(super) struct PartitionBatch {
    order: usize,
    batch_index: usize,
    is_last: bool,
    features_read: u64,
    max_batch_bytes: usize,
    reader_ns: u64,
    pub(super) items: Vec<PartitionItem>,
}

pub(super) struct PartitionBatchMeta {
    pub(super) order: usize,
    pub(super) batch_index: usize,
    pub(super) is_last: bool,
    pub(super) features_read: u64,
    pub(super) max_batch_bytes: usize,
    pub(super) reader_ns: u64,
}

type PartitionResult<'a> = Result<ChargedPartitionBatch<'a>, PipelineError>;

#[derive(Default)]
struct PendingPartitionBatches<'a> {
    batches: std::collections::BTreeMap<usize, ChargedPartitionBatch<'a>>,
}

struct ChargedPartitionBatch<'a> {
    // Drop the batch's storage before releasing its charge on cancellation.
    batch: PartitionBatch,
    charge: BatchCharge<'a>,
}

#[derive(Default)]
struct ClaimState {
    stopped: bool,
    next_job: usize,
    next_write: usize,
    parked_bytes: usize,
    max_parked_bytes: usize,
}

impl ClaimState {
    fn can_claim(&self, park_budget: usize) -> bool {
        self.next_job == self.next_write || self.parked_bytes <= park_budget
    }
}

struct ClaimGate {
    park_budget: usize,
    progress: Mutex<ClaimState>,
    changed: Condvar,
}

impl ClaimGate {
    fn new(park_budget: usize) -> Self {
        Self {
            park_budget,
            progress: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    fn claim(&self, partition_count: usize) -> Option<usize> {
        let _wait = wait_span(&WAIT.assemble_claim_window);
        let state = self.progress.lock().expect("assemble write progress lock");
        let mut state = self
            .changed
            .wait_while(state, |state| {
                !state.stopped
                    && state.next_job < partition_count
                    && !state.can_claim(self.park_budget)
            })
            .expect("assemble write progress wait");
        if state.stopped || state.next_job >= partition_count {
            return None;
        }
        let order = state.next_job;
        state.next_job += 1;
        Some(order)
    }

    fn charge(&self, bytes: usize) -> BatchCharge<'_> {
        let mut state = self.progress.lock().expect("assemble write progress lock");
        state.parked_bytes += bytes;
        state.max_parked_bytes = state.max_parked_bytes.max(state.parked_bytes);
        BatchCharge {
            claims: self,
            bytes,
        }
    }

    fn stop_and_notify(&self) {
        // Recover a poisoned lock so shutdown can still wake those workers.
        let mut state = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        state.stopped = true;
        self.changed.notify_all();
    }
}

struct BatchCharge<'a> {
    claims: &'a ClaimGate,
    bytes: usize,
}

impl Drop for BatchCharge<'_> {
    fn drop(&mut self) {
        let mut state = self
            .claims
            .progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let was_over_budget = state.parked_bytes > self.claims.park_budget;
        state.parked_bytes -= self.bytes;
        if was_over_budget && state.parked_bytes <= self.claims.park_budget {
            self.claims.changed.notify_all();
        }
    }
}

struct StopClaimsOnUnwind<'a>(&'a ClaimGate);

impl Drop for StopClaimsOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop_and_notify();
        }
    }
}

fn batch_storage_bytes(batch: &PartitionBatch) -> usize {
    let payload_capacity: usize = batch
        .items
        .iter()
        .filter_map(|item| match item {
            PartitionItem::Encoded(tile) => Some(tile.compressed.capacity()),
            // The descriptor occupies an item slot. Its payload is mmap-backed.
            PartitionItem::RunCopy { .. } => None,
        })
        .sum();
    std::mem::size_of::<ChargedPartitionBatch<'_>>()
        + batch.items.capacity() * std::mem::size_of::<PartitionItem>()
        + payload_capacity
}

#[allow(clippy::too_many_lines)]
pub(super) fn phase_assemble_partitions(
    partitions: &[sort::SortPartition<FeatureOrder>],
    mut pmtiles: PmtilesWriter,
    contract: TileContract,
    compression: sort::ChunkCompression,
    resources: &crate::resources::Resources,
    ocean: Option<&crate::ocean::OceanTiles>,
) -> Result<AssembleCore, PipelineError> {
    use std::collections::BTreeMap;

    let split_target = resources.assemble_split_target;
    let park_budget = resources.assemble_park_budget;
    let union = partition_union(partitions, ocean);
    // H8b: split hot partitions into tile-range pieces. The z7 partition
    // scheme bounds MOST partitions well, but one dense z14-block prefix
    // can put hundreds of encoded MB behind a single ordered slot and one
    // serial merge reader (germany's Berlin partition: 297 MB encoded, 10%
    // of the archive, 3.6s of serial read; the writer starved 12s on
    // ordered batches while the claim window never bound). Pieces make the
    // straggler's read AND its ordered drain incremental. The threshold is
    // 2x the piece target so a split always yields at least two real
    // pieces; the target is overridable for A/Bs and for forcing splits on
    // small extracts (the bit-identity gate builds denmark split and
    // unsplit and compares archives with cmp).
    let mut split_partitions = 0usize;
    let mut split_pieces = 0usize;
    let mut split_union = Vec::with_capacity(union.len());
    for entry in union {
        match entry {
            UnionPartition::Sort(partition)
                if partition.record_bytes() > split_target.saturating_mul(2) =>
            {
                match plan_pieces(partition, compression, split_target)
                    .map_err(PipelineError::from)?
                {
                    Some(pieces) => {
                        split_partitions += 1;
                        split_pieces += pieces.len();
                        split_union.extend(pieces.into_iter().map(UnionPartition::SortPiece));
                    }
                    None => split_union.push(UnionPartition::Sort(partition)),
                }
            }
            entry => split_union.push(entry),
        }
    }
    let union = split_union;
    crate::telemetry::emit_counter_usize("assemble_split_partitions", split_partitions);
    crate::telemetry::emit_counter_usize("assemble_split_pieces", split_pieces);
    let partition_count = union.len();
    if partition_count == 0 {
        return Ok(AssembleCore {
            features_read: 0,
            pmtiles,
            tally: WriteTally::default(),
            max_batch_bytes: 0,
            reader_ns: 0,
            reader_total_ns: 0,
            partition_workers: 0,
            partition_count: 0,
        });
    }

    let worker_count = resources.assemble_workers(partition_count);
    // The ordered writer may have to wait for the earliest unfinished
    // partition while later batches hold the budget. That partition can
    // always start, and every admitted partition can finish sending. This
    // makes the budget a soft limit, with up to all active workers' output
    // still to arrive when claims pause.
    let claims = ClaimGate::new(park_budget);
    let claims = &claims;
    let (tx, rx) = mpsc::channel::<PartitionResult<'_>>();

    let assemble_budget = resources.assemble_batch;
    let artifact_ctx = ocean.map(ArtifactPartitionCtx::new).transpose()?;

    let mut features_read: u64 = 0;
    let mut tally = WriteTally::default();
    let mut max_batch_bytes: usize = 0;
    let mut reader_max_ns: u64 = 0;
    let mut reader_total_ns: u64 = 0;
    let mut current_partition_encoded: usize = 0;
    let mut max_partition_encoded: usize = 0;

    let scope_result: Result<(), PipelineError> = std::thread::scope(|s| {
        let mut pending = BTreeMap::<usize, PendingPartitionBatches<'_>>::new();
        // Stop claims before discarding pending batches on unwind.
        let _stop_on_unwind = StopClaimsOnUnwind(claims);
        for _ in 0..worker_count {
            let tx = tx.clone();
            let artifact_ctx = artifact_ctx.as_ref();
            let union_ref = &union;
            s.spawn(move || {
                // A panic can leave a batch missing. Wake parked workers so
                // they drop their senders and the writer sees the channel close.
                let _stop_on_unwind = StopClaimsOnUnwind(claims);
                // The worker's raw batches, recycled across its partitions.
                let mut pool = BatchPool::default();
                while let Some(order) = claims.claim(partition_count) {
                    let result = match &union_ref[order] {
                        UnionPartition::Sort(partition) => {
                            sort::SortPartitionReader::<FeatureOrder>::open(partition, compression)
                                .map_err(PipelineError::from)
                                .and_then(|reader| {
                                    read_encode_partition(
                                        order,
                                        reader,
                                        sort::partition_tile_range(partition.index),
                                        contract,
                                        assemble_budget,
                                        artifact_ctx,
                                        &tx,
                                        claims,
                                        &mut pool,
                                    )
                                })
                        }
                        UnionPartition::SortPiece(piece) => {
                            sort::SortPartitionReader::<FeatureOrder>::open_slices(
                                &piece.sources,
                                compression,
                                (piece.start_tile, piece.end_tile),
                            )
                            .map_err(PipelineError::from)
                            .and_then(|reader| {
                                read_encode_partition(
                                    order,
                                    reader,
                                    (piece.start_tile, piece.end_tile),
                                    contract,
                                    assemble_budget,
                                    artifact_ctx,
                                    &tx,
                                    claims,
                                    &mut pool,
                                )
                            })
                        }
                        UnionPartition::ArtifactOnly { start, end } => artifact_ctx
                            .ok_or_else(|| {
                                PipelineError::internal(
                                    "artifact-only partition without an ocean artifact",
                                )
                            })
                            .and_then(|artifact| {
                                let items = artifact_run_copy_items(*start, *end, artifact)?;
                                send_partition_batch(
                                    &tx,
                                    claims,
                                    PartitionBatch {
                                        order,
                                        batch_index: 0,
                                        is_last: true,
                                        features_read: 0,
                                        max_batch_bytes: 0,
                                        reader_ns: 0,
                                        items,
                                    },
                                )
                            }),
                    };
                    if let Err(err) = result {
                        claims.stop_and_notify();
                        drop(tx.send(Err(err)));
                        break;
                    }
                }
            });
        }
        drop(tx);

        let mut next_write = 0usize;
        let mut next_batch = 0usize;
        let mut current_partition_reader_ns = 0u64;
        // Writer body in an inner closure so every exit path (including `?`
        // errors) falls through to the stop+notify below - workers parked on
        // the claim condvar must always be woken before scope join.
        let writer_result: Result<(), PipelineError> = (|| {
            loop {
                let result = {
                    let _wait = wait_span(&WAIT.assemble_partition_batch);
                    match rx.recv() {
                        Ok(result) => result,
                        Err(_) => break,
                    }
                };
                let charged = result?;
                let batch = &charged.batch;
                if batch.order >= partition_count {
                    return Err(PipelineError::internal(format!(
                        "assemble partition batch has invalid order {} of {partition_count}",
                        batch.order
                    )));
                }
                let batch_order = batch.order;
                let batch_index = batch.batch_index;
                let state = pending.entry(batch_order).or_default();
                if state.batches.insert(batch_index, charged).is_some() {
                    return Err(PipelineError::internal(format!(
                        "duplicate assemble partition batch {batch_index} for partition {batch_order}"
                    )));
                }

                while pending
                    .get(&next_write)
                    .is_some_and(|state| state.batches.contains_key(&next_batch))
                {
                    let state = pending
                        .get_mut(&next_write)
                        .expect("ready partition exists");
                    let ChargedPartitionBatch { batch, charge } = state
                        .batches
                        .remove(&next_batch)
                        .expect("ready batch exists");
                    let batch_is_last = batch.is_last;
                    features_read += batch.features_read;
                    max_batch_bytes = max_batch_bytes.max(batch.max_batch_bytes);
                    reader_total_ns += batch.reader_ns;
                    current_partition_reader_ns += batch.reader_ns;
                    for item in batch.items {
                        match item {
                            PartitionItem::Encoded(tile) => {
                                current_partition_encoded +=
                                    std::mem::size_of::<EncodedTile>() + tile.compressed.len();
                                tally.write_encoded(&mut pmtiles, &tile)?;
                            }
                            PartitionItem::RunCopy {
                                tile_id,
                                run_length,
                                blob,
                            } => {
                                let ocean = ocean.ok_or_else(|| {
                                    PipelineError::internal(
                                        "artifact run copy without an ocean artifact",
                                    )
                                })?;
                                tally.write_run_copy(
                                    &mut pmtiles,
                                    tile_id,
                                    run_length,
                                    &ocean.raw_blob(blob)?,
                                )?;
                            }
                        }
                    }
                    drop(charge);
                    if batch_is_last {
                        if !state.batches.is_empty() {
                            return Err(PipelineError::internal(format!(
                                "assemble partition {next_write} received batches after final marker"
                            )));
                        }
                        reader_max_ns = reader_max_ns.max(current_partition_reader_ns);
                        current_partition_reader_ns = 0;
                        max_partition_encoded =
                            max_partition_encoded.max(current_partition_encoded);
                        current_partition_encoded = 0;
                        pending.remove(&next_write);
                        next_write += 1;
                        next_batch = 0;
                        // The next partition can start even above budget.
                        let mut state = claims
                            .progress
                            .lock()
                            .expect("assemble write progress lock");
                        state.next_write = next_write;
                        claims.changed.notify_all();
                    } else {
                        next_batch += 1;
                    }
                }
            }

            if next_write != partition_count {
                // Worker errors were returned above. A worker panic takes
                // precedence over this error when the scope joins.
                return Err(PipelineError::internal(format!(
                    "assemble partition worker stopped after {next_write} of {partition_count} partitions"
                )));
            }
            Ok(())
        })();

        // Wake waiting workers and disconnect active senders on writer exit.
        claims.stop_and_notify();
        drop(rx);
        writer_result
    });
    scope_result?;

    let state = claims.progress.lock().map_err(|_| {
        PipelineError::internal("assemble write progress lock poisoned".to_string())
    })?;
    crate::telemetry::emit_counter_usize("assemble_parked_bytes_hwm", state.max_parked_bytes);
    crate::telemetry::emit_counter_usize("assemble_partition_encoded_max", max_partition_encoded);

    Ok(AssembleCore {
        features_read,
        pmtiles,
        tally,
        max_batch_bytes,
        reader_ns: reader_max_ns,
        reader_total_ns,
        partition_workers: worker_count,
        partition_count,
    })
}

/// One raw batch handed from a partition's merge reader to its encoder
/// thread: the batch metadata and the pending tiles. The encoder's
/// `ArtifactCursor` holds the range end that artifact gap filling runs to
/// once `meta.is_last` arrives.
type RawPartitionBatch = (PartitionBatchMeta, RawBatch);

/// Raw batches a partition worker reuses across its partitions. A worker
/// circulates at most `TOKENS` of them: one being filled by the reader, one
/// queued on the capacity-one channel, one being encoded - the overlap the
/// reader/encoder split exists for. Encoded batches come back on a channel
/// that never blocks, so neither side can wait on the other while holding a
/// token the other needs: when the reader finds none free, every token it
/// does not hold is queued, encoding, or already on its way back.
#[derive(Default)]
struct BatchPool {
    free: Vec<RawBatch>,
    created: usize,
}

impl BatchPool {
    const TOKENS: usize = 3;
}

/// Take a batch: a free one, one the encoder has returned, a new one while
/// the worker holds fewer than `TOKENS`, or else wait for a return. `None`
/// when the encoder has stopped; its error surfaces at the join.
fn acquire_batch(
    pool: &mut BatchPool,
    returned: &std::sync::mpsc::Receiver<RawBatch>,
) -> Option<RawBatch> {
    if let Some(batch) = pool.free.pop() {
        return Some(batch);
    }
    if let Ok(batch) = returned.try_recv() {
        return Some(batch);
    }
    if pool.created < BatchPool::TOKENS {
        pool.created += 1;
        return Some(RawBatch::default());
    }
    let _wait = wait_span(&WAIT.assemble_encode_backpressure);
    returned.recv().ok()
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn read_encode_partition<'a>(
    order: usize,
    mut reader: sort::SortPartitionReader<FeatureOrder>,
    tile_range: (u64, u64),
    contract: TileContract,
    assemble_budget: usize,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
    tx: &mpsc::Sender<PartitionResult<'a>>,
    claims: &'a ClaimGate,
    pool: &mut BatchPool,
) -> Result<(), PipelineError> {
    const BATCH_SIZE: usize = 4096;

    // For a whole partition this is its tile range; for a piece, the piece's
    // sub-range - artifact gap filling covers exactly this span, so pieces
    // of one partition tile-partition its artifact coverage too.
    let (range_start, partition_end) = tile_range;

    // Read/encode overlap (H8): the worker thread stays the serial merge
    // reader; a scoped encoder thread runs the rayon encode (which appends
    // the artifact ocean) + artifact planning + send. sync_channel(1) lets
    // the reader pull batch N+1 while batch N encodes - previously the
    // reader sat idle through every encode. RAM bound: one extra raw batch
    // (assemble_budget, 32 MB default) in flight per worker. Batch order
    // within the partition is preserved by channel FIFO; the artifact
    // cursor lives on the encoder thread where batches stay sequential.
    // Error cascade: an encoder error drops batch_rx, the reader's send
    // fails and it stops; a reader error drops batch_tx and the encoder
    // drains out - either error surfaces after the join.
    std::thread::scope(|scope| -> Result<(), PipelineError> {
        let (batch_tx, batch_rx) = std::sync::mpsc::sync_channel::<RawPartitionBatch>(1);
        // Unbounded: returning a batch never blocks the encoder (see
        // BatchPool); it holds at most the worker's token count.
        let (return_tx, return_rx) = std::sync::mpsc::channel::<RawBatch>();
        let writer_tx = tx.clone();
        let encoder = scope.spawn(move || -> Result<(), PipelineError> {
            let mut artifact_cursor = ArtifactCursor {
                next: range_start,
                end: partition_end,
            };
            while let Ok((meta, mut batch)) = batch_rx.recv() {
                let output = encode_partition_output(
                    contract,
                    &meta,
                    &batch,
                    artifact,
                    &mut artifact_cursor,
                )?;
                send_partition_batch(&writer_tx, claims, output)?;
                batch.recycle(assemble_budget);
                drop(return_tx.send(batch)); // reader gone: the batch drops
            }
            Ok(())
        });

        let read_result: Result<(), PipelineError> = (|| {
            let Some(mut batch) = acquire_batch(pool, &return_rx) else {
                return Ok(());
            };
            let mut batch_features_read: u64 = 0;
            // The open tile, if any. Every opened tile holds at least the
            // record that opened it.
            let mut current: Option<TileId> = None;
            let mut current_tile_bytes: usize = 0;
            let mut batch_bytes: usize = 0;
            let mut batch_index = 0usize;
            let mut read_started = std::time::Instant::now();

            loop {
                // Peek first: a record that opens a new tile must land in
                // the batch that tile goes to, which is decided only once
                // the open tile is closed below.
                let Some(key) = reader.peek_key() else {
                    if current.is_some() {
                        batch_bytes += 32 + current_tile_bytes;
                    }
                    let mut reader_ns = 0;
                    add_reader_elapsed(&mut reader_ns, read_started);
                    let meta = PartitionBatchMeta {
                        order,
                        batch_index,
                        is_last: true,
                        features_read: batch_features_read,
                        max_batch_bytes: if batch.is_empty() { 0 } else { batch_bytes },
                        reader_ns,
                    };
                    let send_result = {
                        let _wait = wait_span(&WAIT.assemble_encode_backpressure);
                        batch_tx.send((meta, batch))
                    };
                    drop(send_result); // encoder may have exited on error
                    break;
                };

                let tile_id = key.tile();
                let layer = record_layer(key)?;
                if current != Some(tile_id) {
                    if current.is_some() {
                        batch_bytes += 32 + current_tile_bytes;
                        if batch.len() >= BATCH_SIZE || batch_bytes >= assemble_budget {
                            let mut reader_ns = 0;
                            add_reader_elapsed(&mut reader_ns, read_started);
                            let meta = PartitionBatchMeta {
                                order,
                                batch_index,
                                is_last: false,
                                features_read: batch_features_read,
                                max_batch_bytes: batch_bytes,
                                reader_ns,
                            };
                            let send_result = {
                                let _wait = wait_span(&WAIT.assemble_encode_backpressure);
                                batch_tx.send((meta, batch))
                            };
                            if send_result.is_err() {
                                // Encoder exited on error; its error surfaces
                                // at the join below.
                                return Ok(());
                            }
                            let Some(next) = acquire_batch(pool, &return_rx) else {
                                return Ok(());
                            };
                            batch = next;
                            batch_index += 1;
                            batch_features_read = 0;
                            batch_bytes = 0;
                            read_started = std::time::Instant::now();
                        }
                    }
                    batch.begin_tile(tile_id)?;
                    current = Some(tile_id);
                    current_tile_bytes = 0;
                }
                let (_, range) = reader
                    .next_into(batch.bytes_mut())?
                    .ok_or_else(|| PipelineError::internal("sort merge lost a peeked record"))?;
                let data_len = range.len();
                batch.push_feature_range(layer, key.rank(), range)?;
                batch_features_read += 1;
                current_tile_bytes += 32 + data_len;
            }
            Ok(())
        })();

        drop(batch_tx);
        let encode_result = encoder.join().expect("assemble partition encoder panicked");
        // The encoder is gone, so every batch it returned is in the channel.
        pool.free.extend(return_rx.try_iter());
        read_result?;
        encode_result
    })
}

fn encode_partition_output(
    contract: TileContract,
    meta: &PartitionBatchMeta,
    pending_tiles: &RawBatch,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
    artifact_cursor: &mut ArtifactCursor,
) -> Result<PartitionBatch, PipelineError> {
    let encoded_tiles = if pending_tiles.is_empty() {
        Vec::new()
    } else {
        encode_partition_batch(pending_tiles, contract, artifact)?
    };
    let items = if let Some(artifact) = artifact {
        plan_artifact_items(artifact, artifact_cursor, encoded_tiles, meta.is_last)?
    } else {
        encoded_tiles
            .into_iter()
            .map(PartitionItem::Encoded)
            .collect()
    };
    Ok(PartitionBatch {
        order: meta.order,
        batch_index: meta.batch_index,
        is_last: meta.is_last,
        features_read: meta.features_read,
        max_batch_bytes: meta.max_batch_bytes,
        reader_ns: meta.reader_ns,
        items,
    })
}

#[cfg(test)]
pub(super) fn encode_and_send_partition_batch(
    tx: &mpsc::Sender<Result<PartitionBatch, PipelineError>>,
    contract: TileContract,
    meta: &PartitionBatchMeta,
    pending_tiles: &RawBatch,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
    artifact_cursor: &mut ArtifactCursor,
) -> Result<(), PipelineError> {
    let batch = encode_partition_output(contract, meta, pending_tiles, artifact, artifact_cursor)?;
    tx.send(Ok(batch))
        .map_err(|_| PipelineError::failed("assemble partition receiver stopped"))
}

fn partition_union<'a>(
    partitions: &'a [sort::SortPartition<FeatureOrder>],
    ocean: Option<&crate::ocean::OceanTiles>,
) -> Vec<UnionPartition<'a>> {
    let Some(ocean) = ocean else {
        return partitions.iter().map(UnionPartition::Sort).collect();
    };
    let mut by_index = std::collections::BTreeMap::new();
    for partition in partitions {
        by_index.insert(partition.index, partition);
    }
    let mut union = Vec::new();
    for index in 0..sort::SORT_PARTITIONS {
        let (start, end) = sort::partition_tile_range(index);
        if let Some(partition) = by_index.get(&index) {
            union.push(UnionPartition::Sort(partition));
        } else if !ocean.runs_in(start, end).is_empty() {
            union.push(UnionPartition::ArtifactOnly { start, end });
        }
    }
    union
}

fn send_partition_batch<'a>(
    tx: &mpsc::Sender<PartitionResult<'a>>,
    claims: &'a ClaimGate,
    batch: PartitionBatch,
) -> Result<(), PipelineError> {
    let charge = claims.charge(batch_storage_bytes(&batch));
    tx.send(Ok(ChargedPartitionBatch { batch, charge }))
        .map_err(|_| PipelineError::failed("assemble partition receiver stopped"))
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn add_reader_elapsed(reader_ns: &mut u64, started: std::time::Instant) {
    *reader_ns += started.elapsed().as_nanos() as u64;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn queued_batch_holds_its_storage_charge_through_drain() {
        let mut compressed = vec![0];
        compressed.reserve(64);
        let payload_capacity = compressed.capacity();
        let mut items = vec![
            PartitionItem::Encoded(EncodedTile {
                tile_id: TileId::at(1, 0, 0),
                compressed,
            }),
            PartitionItem::RunCopy {
                tile_id: TileId::at(1, 1, 0),
                run_length: 1,
                blob: crate::archive::BlobRef {
                    offset: 0,
                    length: 1_000,
                },
            },
        ];
        items.reserve(3);
        let bytes = std::mem::size_of::<ChargedPartitionBatch<'_>>()
            + items.capacity() * std::mem::size_of::<PartitionItem>()
            + payload_capacity;
        let claims = ClaimGate::new(bytes - 1);
        assert_eq!(claims.claim(3), Some(0));
        assert_eq!(claims.claim(3), Some(1));
        let (tx, rx) = mpsc::channel();
        send_partition_batch(
            &tx,
            &claims,
            PartitionBatch {
                order: 1,
                batch_index: 0,
                is_last: true,
                features_read: 0,
                max_batch_bytes: 0,
                reader_ns: 0,
                items,
            },
        )
        .expect("send charged batch");
        {
            let state = claims.progress.lock().expect("assemble progress lock");
            assert_eq!(state.parked_bytes, bytes);
            assert!(!state.can_claim(claims.park_budget));
        }

        let ChargedPartitionBatch { batch, charge } =
            rx.recv().expect("receive batch").expect("batch ok");
        assert_eq!(
            claims
                .progress
                .lock()
                .expect("assemble progress lock")
                .parked_bytes,
            bytes
        );
        drop(batch);
        drop(charge);

        let state = claims.progress.lock().expect("assemble progress lock");
        assert_eq!(state.parked_bytes, 0);
        assert_eq!(state.max_parked_bytes, bytes);
        assert!(state.can_claim(claims.park_budget));
    }

    #[test]
    fn earliest_unfinished_partition_can_claim_above_budget() {
        let claims = ClaimGate::new(1);
        let _charge = claims.charge(2);
        let mut state = claims.progress.lock().expect("assemble progress lock");
        state.next_job = 1;
        assert!(!state.can_claim(claims.park_budget));
        state.next_write = 1;
        assert!(state.can_claim(claims.park_budget));
    }

    #[test]
    fn worker_panic_releases_a_parked_workers_sender() {
        use std::time::Duration;

        let claims = ClaimGate::new(1);
        let claims = &claims;
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let state = claims.progress.lock().expect("assemble progress lock");
                // Signal under the lock so shutdown cannot race ahead of the wait.
                waiting_tx.send(()).expect("test is waiting for the worker");
                // Bound the wait so a regression cannot hang the test's join.
                let (_state, _) = claims
                    .changed
                    .wait_timeout_while(state, Duration::from_secs(10), |state| !state.stopped)
                    .expect("assemble progress wait");
                drop(tx);
            });
            waiting_rx.recv().expect("worker reached the claim gate");
            let panicking_worker = scope.spawn(|| {
                let _stop_on_unwind = StopClaimsOnUnwind(claims);
                panic!("injected assemble worker panic");
            });
            assert!(panicking_worker.join().is_err());
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
        });
    }

    fn tile(raw: u64) -> TileId {
        TileId::new(raw).unwrap()
    }

    fn key(tile: TileId, layer: u8, rank: u16) -> sort::SortKey {
        sort::SortKey::new(tile, Layer::ALL[usize::from(layer)], rank)
    }

    #[test]
    fn records_with_an_unknown_layer_byte_are_refused_at_read_back() {
        let forged = sort::SortKey::from_raw(
            sort::SortKey::tile_start(TileId::at(3, 4, 5).raw()).raw() | (255 << 16),
        );
        let error = record_layer(forged).expect_err("layer byte 255 names no layer");
        assert!(
            error
                .to_string()
                .contains("unknown layer id 255 in tile 3/4/5"),
            "{error}"
        );
        assert_eq!(error.kind(), crate::ErrorKind::Failed);
        assert_eq!(
            record_layer(key(TileId::at(3, 4, 5), Layer::Ocean as u8, 0)).unwrap(),
            Layer::Ocean
        );

        // End to end: the forged record goes through a chunk file and the
        // partition reader, and assembly fails with the diagnostic.
        let dir = tempfile::tempdir().unwrap();
        let mut writer = sort::SortWriter::<FeatureOrder>::new(
            dir.path(),
            1_000_000,
            sort::ChunkCompression::None,
        )
        .unwrap();
        writer
            .push(sort::SortRecord {
                key: forged,
                data: crate::wire_format::encode_feature_data(
                    0,
                    crate::mvt::GeomType::Point,
                    &[9, 0, 0],
                    &[],
                    14,
                ),
            })
            .unwrap();
        let mut reader = writer.finish().unwrap();
        let partitions = reader.take_partitions();
        let partition = &partitions[0];
        let source = sort::SortPartitionReader::<FeatureOrder>::open(
            partition,
            sort::ChunkCompression::None,
        )
        .unwrap();
        let claims = ClaimGate::new(1 << 20);
        let (tx, _rx) = mpsc::channel();
        let contract = TileContract::Mvt {
            compression: super::super::super::TileCompression::Gzip,
            level: 6,
        };
        let error = read_encode_partition(
            0,
            source,
            sort::partition_tile_range(partition.index),
            contract,
            1 << 20,
            None,
            &tx,
            &claims,
            &mut BatchPool::default(),
        )
        .expect_err("assembly refuses the forged layer byte");
        assert!(
            error
                .to_string()
                .contains("unknown layer id 255 in tile 3/4/5"),
            "{error}"
        );
        assert_eq!(error.kind(), crate::ErrorKind::Failed);
    }

    /// Records spread across one z14-block partition with a deliberately hot
    /// tile band, plus neighbor-partition records so chunks carry multiple
    /// sections. A leading flush forces a whole-file source as well.
    fn push_piece_fixture(writer: &mut sort::SortWriter<sort::ByteOrder>, partition: usize) {
        let base = sort::partition_start_tile_id(partition).raw();
        let neighbor_base = sort::partition_start_tile_id(partition + 1).raw();
        for i in 0..50u64 {
            let tile_id = base + i * 16 + 3;
            let mut data = vec![0u8; 24];
            data[..8].copy_from_slice(&tile_id.to_le_bytes());
            data[8] = 0xEE;
            writer
                .push(sort::SortRecord {
                    key: key(tile(tile_id), 6, 1),
                    data: data.into_boxed_slice(),
                })
                .unwrap();
        }
        writer.flush().unwrap();
        for i in 0..2048u64 {
            let tile_id = base + i * 8;
            let payload_len = if (1000..1100).contains(&i) {
                512
            } else {
                8 + usize::try_from(i % 37).unwrap()
            };
            let mut data = vec![0u8; payload_len];
            data[..8].copy_from_slice(&tile_id.to_le_bytes());
            #[allow(clippy::cast_possible_truncation)]
            let layer = (i % 5) as u8;
            writer
                .push(sort::SortRecord {
                    key: key(tile(tile_id), layer, 0),
                    data: data.into_boxed_slice(),
                })
                .unwrap();
            if i % 3 == 0 {
                writer
                    .push(sort::SortRecord {
                        key: key(tile(neighbor_base + (i % 16)), 0, 0),
                        data: Box::from(i.to_le_bytes().as_slice()),
                    })
                    .unwrap();
            }
        }
    }

    #[test]
    fn partition_pieces_concatenate_to_whole_partition() {
        for compression in [sort::ChunkCompression::None, sort::ChunkCompression::Lz4] {
            let dir = tempfile::tempdir().unwrap();
            let mut writer =
                sort::SortWriter::<sort::ByteOrder>::new(dir.path(), 16 * 1024, compression)
                    .unwrap();
            let first_tile = TileId::at(14, 0, 0);
            let partition_index = key(first_tile, 0, 0).partition() + 5;
            push_piece_fixture(&mut writer, partition_index);
            writer.flush().unwrap();
            let mut reader = writer.finish().unwrap();
            let partitions = reader.take_partitions();
            let target = partitions
                .iter()
                .find(|candidate| candidate.index == partition_index)
                .expect("fixture partition present");

            let mut whole = Vec::new();
            let mut whole_bytes = 0u64;
            let mut whole_reader =
                sort::SortPartitionReader::<sort::ByteOrder>::open(target, compression).unwrap();
            while let Some(record) = whole_reader.next().unwrap() {
                whole_bytes += 12 + record.data.len() as u64;
                whole.push((record.key, record.data));
            }
            if compression == sort::ChunkCompression::None {
                assert_eq!(
                    target.record_bytes(),
                    whole_bytes,
                    "uncompressed extents are exact record bytes"
                );
            }

            let pieces = plan_pieces(target, compression, 8 * 1024)
                .unwrap()
                .expect("fixture is large enough to split");
            assert!(pieces.len() >= 2, "got {} pieces", pieces.len());
            let (range_start, range_end) = sort::partition_tile_range(partition_index);
            assert_eq!(pieces.first().unwrap().start_tile, range_start);
            assert_eq!(pieces.last().unwrap().end_tile, range_end);

            let mut concat = Vec::new();
            let mut prev_end = range_start;
            for piece in &pieces {
                assert_eq!(
                    piece.start_tile, prev_end,
                    "pieces must tile the partition range"
                );
                prev_end = piece.end_tile;
                let mut piece_reader = sort::SortPartitionReader::<sort::ByteOrder>::open_slices(
                    &piece.sources,
                    compression,
                    (piece.start_tile, piece.end_tile),
                )
                .unwrap();
                while let Some(record) = piece_reader.next().unwrap() {
                    let tile_id = record.key.tile().raw();
                    assert!(
                        tile_id >= piece.start_tile && tile_id < piece.end_tile,
                        "record tile {tile_id} escaped piece [{}, {})",
                        piece.start_tile,
                        piece.end_tile
                    );
                    concat.push((record.key, record.data));
                }
            }
            assert_eq!(
                concat.len(),
                whole.len(),
                "piece union drops or duplicates records"
            );
            for (got, want) in concat.iter().zip(&whole) {
                assert_eq!(got.0, want.0);
                assert_eq!(got.1, want.1);
            }
        }
    }

    #[test]
    fn plan_pieces_refuses_unsplittable_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = sort::SortWriter::<sort::ByteOrder>::new(
            dir.path(),
            1_000_000,
            sort::ChunkCompression::None,
        )
        .unwrap();
        let z7_tile = TileId::at(7, 0, 0);
        let z7_key = key(z7_tile, 0, 0);
        writer
            .push(sort::SortRecord {
                key: z7_key,
                data: Box::from(z7_key.raw().to_le_bytes().as_slice()),
            })
            .unwrap();
        let z14_tile = TileId::at(14, 0, 0);
        let z14_key = key(z14_tile, 0, 0);
        writer
            .push(sort::SortRecord {
                key: z14_key,
                data: Box::from(z14_key.raw().to_le_bytes().as_slice()),
            })
            .unwrap();
        let mut reader = writer.finish().unwrap();
        let partitions = reader.take_partitions();
        let z7_partition = partitions
            .iter()
            .find(|partition| partition.index == z7_key.partition())
            .unwrap();
        let z14_partition = partitions
            .iter()
            .find(|partition| partition.index == z14_key.partition())
            .unwrap();
        assert!(
            plan_pieces(z7_partition, sort::ChunkCompression::None, 1)
                .unwrap()
                .is_none()
        );

        assert!(choose_bucket_cuts(&[0, 0], 1, MAX_PIECES).is_none());
        assert!(
            plan_pieces(z14_partition, sort::ChunkCompression::None, 0)
                .unwrap()
                .is_none()
        );
    }
}
