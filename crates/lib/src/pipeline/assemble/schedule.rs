//! Partition scheduling: the union of sort partitions and ocean-only
//! ranges (artifact runs, computed full fills), hot-partition pieces, the claim budget, the workers that each
//! read and encode one slot at a time, and the ordered writer that drains
//! them.

use std::sync::{Condvar, Mutex, PoisonError, mpsc};

use crate::archive::PmtilesWriter;
use crate::shortbread::Layer;
use crate::sort::{self, FeatureOrder};
use crate::telemetry::{WAIT, wait_span};
#[cfg(test)]
use crate::tiling::TileId;

use super::super::{PipelineError, TileContract};
use super::artifact::ArtifactPartitionCtx;
#[cfg(test)]
use super::encode::encode_partition_batch;
use super::encode::{check_contract, encode_pending_tile};
use super::gaps::{
    FillPayloads, GapCursor, GapSources, append_fills, fill_features, fill_tile_bytes,
    max_fill_run_tile_bytes, plan_gap_items,
};
use super::report::{RunCopy, RunCopyCoalescer, WriteTally};
use super::{EncodedTile, PartitionItem, RawBatch, RunPayload};
use crate::ocean::fills::{FillCursor, FillSpans};

/// Partition scheduling is the union of ordinary sort sources and
/// ocean-only ranges, served from the artifact and the computed full-fill
/// spans. The latter deliberately avoids creating an empty merge
/// heap for copy-only work. Hot sort partitions are replaced by consecutive
/// `SortPiece` entries (contiguous tile-id sub-ranges of one partition), so
/// the ordered writer sees them as ordinary extra order slots and drains
/// tiles in the same global Hilbert order as an unsplit run.
enum UnionPartition<'a> {
    Sort(&'a sort::SortPartition<FeatureOrder>),
    SortPiece(SortPiece),
    GapOnly { start: u64, end: u64 },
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

/// A slot is read and encoded serially by one worker, so a hot partition
/// splits finely enough that no slot holds a large share of the run.
const MAX_PIECES: u64 = 128;

/// Choose piece cut points as bucket indices: each byte quantile snaps to
/// the nearest eligible edge (ties to the lower). An eligible edge has
/// record bytes on both sides, and of a run of edges with equal bytes
/// before them only the lowest is eligible, so no piece is record-empty and
/// an early light bucket can still be cut off a heavy final one. A bucket is
/// never split, so the fattest achievable piece is bounded by the fattest
/// bucket; balance is in decoded sort bytes only, and an artifact-only gap
/// goes wholly to one side. Returns `None` when there is nothing to cut,
/// which includes a single occupied bucket wherever it sits.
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
    // (edge, record bytes before it) for every eligible interior edge.
    let mut edges: Vec<(usize, u64)> = Vec::new();
    let mut acc = 0u64;
    for (bucket, &bytes) in bucket_bytes.iter().enumerate().take(bucket_count - 1) {
        acc += bytes;
        if acc > 0 && acc < total && edges.last().is_none_or(|&(_, before)| before != acc) {
            edges.push((bucket + 1, acc));
        }
    }
    if edges.is_empty() {
        return None;
    }
    let pieces_wanted = total.div_ceil(target_bytes).clamp(2, max_pieces);
    // Quantile q sits at total * q / pieces_wanted; distances are compared
    // scaled by pieces_wanted, exactly, in u128.
    let scaled = |before: u64| u128::from(before) * u128::from(pieces_wanted);
    let mut cuts = vec![0usize];
    let mut lower = 0usize;
    for quantile in 1..pieces_wanted {
        let target = u128::from(total) * u128::from(quantile);
        // The first eligible edge at or past the quantile; the nearest edge
        // is it or its predecessor. Quantiles rise, so the search resumes.
        while lower < edges.len() && scaled(edges[lower].1) < target {
            lower += 1;
        }
        let pick = match (lower.checked_sub(1), edges.get(lower)) {
            (Some(below), Some(&(_, above_bytes))) => {
                if target - scaled(edges[below].1) <= scaled(above_bytes) - target {
                    below
                } else {
                    lower
                }
            }
            (Some(below), None) => below,
            (None, _) => lower,
        };
        cuts.push(edges[pick].0);
    }
    cuts.dedup();
    cuts.push(bucket_count);
    Some(cuts)
}

/// Plan a hot partition's pieces from its sources' bucket directories alone:
/// exact decoded bytes per bucket, cuts at bucket edges. No record is read
/// before the workers start; each piece reader validates the directory
/// entries it is routed by.
fn plan_pieces<O: sort::RecordOrder>(
    partition: &sort::SortPartition<O>,
    compression: sort::ChunkCompression,
    target_bytes: u64,
) -> Result<Option<Vec<SortPiece>>, sort::ChunkStoreError> {
    let geometry = sort::BucketGeometry::of(partition.index);
    if geometry.end - geometry.start < 2 || target_bytes == 0 {
        return Ok(None);
    }
    let directories = partition.directories(compression)?;
    let mut bucket_bytes = vec![0u64; geometry.count];
    for directory in &directories {
        for (bucket, bytes) in directory.bucket_bytes() {
            bucket_bytes[bucket] += bytes;
        }
    }
    let Some(cuts) = choose_bucket_cuts(&bucket_bytes, target_bytes, MAX_PIECES) else {
        return Ok(None);
    };

    let mut pieces = Vec::with_capacity(cuts.len() - 1);
    for pair in cuts.windows(2) {
        let (cut_start, cut_end) = (pair[0], pair[1]);
        let end_tile = if cut_end == geometry.count {
            geometry.end
        } else {
            geometry.tiles(cut_end).0
        };
        pieces.push(SortPiece {
            start_tile: geometry.tiles(cut_start).0,
            end_tile,
            sources: directories
                .iter()
                .filter_map(|directory| directory.slice(cut_start, cut_end))
                .collect(),
        });
    }
    Ok(Some(pieces))
}

type PiecePlan = Result<Option<Vec<SortPiece>>, sort::ChunkStoreError>;

/// Plan every hot partition's pieces, keyed by union index. Planning opens
/// and reads one bucket directory per source (hundreds per partition at
/// planet), so it runs on up to the assemble worker count of scoped threads
/// rather than serially before the workers start: done serially, it held
/// planet assemble at one core for about six seconds. Every partition is
/// planned independently of the others and every directory read opens its
/// own file, so the plans equal the serial planner's; the caller takes the
/// first error in union order.
fn plan_hot_partitions(
    union: &[UnionPartition<'_>],
    compression: sort::ChunkCompression,
    split_target: u64,
    resources: &crate::resources::Resources,
) -> std::collections::BTreeMap<usize, PiecePlan> {
    let hot: Vec<(usize, &sort::SortPartition<FeatureOrder>)> = union
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            UnionPartition::Sort(partition)
                if partition.record_bytes() > split_target.saturating_mul(2) =>
            {
                Some((index, *partition))
            }
            _ => None,
        })
        .collect();
    if hot.is_empty() {
        return std::collections::BTreeMap::new();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = resources.assemble_workers(hot.len());
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut plans = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&(index, partition)) = hot.get(i) else {
                            return plans;
                        };
                        plans.push((index, plan_pieces(partition, compression, split_target)));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| match handle.join() {
                Ok(plans) => plans,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}

pub(super) struct AssembleCore {
    pub(super) features_read: u64,
    pub(super) pmtiles: PmtilesWriter,
    pub(super) tally: WriteTally,
    pub(super) max_tile_bytes: usize,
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
    /// The largest tile's raw record bytes in this chunk.
    max_tile_bytes: usize,
    reader_ns: u64,
    pub(super) items: Vec<PartitionItem>,
}

#[cfg(test)]
pub(super) struct PartitionBatchMeta {
    pub(super) order: usize,
    pub(super) batch_index: usize,
    pub(super) is_last: bool,
    pub(super) features_read: u64,
    pub(super) max_tile_bytes: usize,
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

/// Write one maximal run, reading an artifact payload from the artifact.
fn write_run(
    tally: &mut WriteTally,
    pmtiles: &mut PmtilesWriter,
    ocean: Option<&crate::ocean::OceanTiles>,
    fill_payloads: &FillPayloads,
    run: RunCopy,
) -> Result<(), PipelineError> {
    match run.payload {
        RunPayload::Artifact(blob) => {
            let ocean = ocean.ok_or_else(|| {
                PipelineError::internal("artifact run copy without an ocean artifact")
            })?;
            tally.write_run_copy(pmtiles, run.tile_id, run.run_length, &ocean.raw_blob(blob)?)
        }
        RunPayload::Fill { copies } => tally.write_run_copy(
            pmtiles,
            run.tile_id,
            run.run_length,
            fill_payloads.get(run.tile_id, copies)?,
        ),
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn phase_assemble_partitions(
    partitions: &[sort::SortPartition<FeatureOrder>],
    mut pmtiles: PmtilesWriter,
    contract: TileContract,
    compression: sort::ChunkCompression,
    resources: &crate::resources::Resources,
    ocean: Option<&crate::ocean::OceanTiles>,
    fills: &FillSpans,
) -> Result<AssembleCore, PipelineError> {
    use std::collections::BTreeMap;

    let split_target = resources.assemble_split_target;
    let park_budget = resources.assemble_park_budget;
    let artifact_ctx = ocean.map(ArtifactPartitionCtx::new).transpose()?;
    let gaps = GapSources {
        artifact: artifact_ctx.as_ref(),
        fills,
    };
    let fill_record = crate::ocean::fills::full_fill_record();
    let fill_payloads = FillPayloads::encode(fills, contract, &fill_record)?;
    let union = partition_union(partitions, &gaps);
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
    let mut plans = plan_hot_partitions(&union, compression, split_target, resources);
    let mut split_partitions = 0usize;
    let mut split_pieces = 0usize;
    let mut split_union = Vec::with_capacity(union.len());
    for (index, entry) in union.into_iter().enumerate() {
        // The first error in union order, as the serial planner returned.
        match plans
            .remove(&index)
            .transpose()
            .map_err(PipelineError::from)?
        {
            Some(Some(pieces)) => {
                split_partitions += 1;
                split_pieces += pieces.len();
                split_union.extend(pieces.into_iter().map(UnionPartition::SortPiece));
            }
            _ => split_union.push(entry),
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
            max_tile_bytes: 0,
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
    // makes the budget a soft limit: while parked bytes are over it, the
    // excess is bounded by the remaining output of the slots already
    // admitted when it was crossed, at most one slot per worker.
    let claims = ClaimGate::new(park_budget);
    let claims = &claims;
    let (tx, rx) = mpsc::channel::<PartitionResult<'_>>();

    let mut features_read: u64 = 0;
    let mut tally = WriteTally::default();
    let mut max_tile_bytes: usize = 0;
    let mut reader_max_ns: u64 = 0;
    let mut reader_total_ns: u64 = 0;
    let mut current_partition_encoded: usize = 0;
    let mut max_partition_encoded: usize = 0;
    // `assemble_writer_tail_ns`: wall time from the latest worker's exit
    // from its claim loop to the end of the ordered drain, final coalesced
    // run included (`write_to` is timed separately). Once every slot is
    // claimed the park budget has nothing left to throttle, so a writer
    // lagging its producers at the end of the phase is exposed here rather
    // than in the claim-window wait. See reference/performance.md, "The
    // ordered writer is off the critical path".
    let phase_started = std::time::Instant::now();
    let last_worker_exit_ns = std::sync::atomic::AtomicU64::new(0);
    let last_worker_exit_ns = &last_worker_exit_ns;
    let mut writer_end_ns: u64 = 0;

    let scope_result: Result<(), PipelineError> = std::thread::scope(|s| {
        let mut pending = BTreeMap::<usize, PendingPartitionBatches<'_>>::new();
        // Stop claims before discarding pending batches on unwind.
        let _stop_on_unwind = StopClaimsOnUnwind(claims);
        for _ in 0..worker_count {
            let tx = tx.clone();
            let gaps = &gaps;
            let fill_record = fill_record.as_slice();
            let union_ref = &union;
            s.spawn(move || {
                // A panic can leave a batch missing. Wake parked workers so
                // they drop their senders and the writer sees the channel close.
                let _stop_on_unwind = StopClaimsOnUnwind(claims);
                // The worker's one-tile buffer, recycled across its slots.
                let mut tile = RawBatch::default();
                while let Some(order) = claims.claim(partition_count) {
                    // Reader setup (opens, prefix replay, priming the merge)
                    // counts as reader time, seeded into the slot's tally.
                    let opened = std::time::Instant::now();
                    let result = match &union_ref[order] {
                        UnionPartition::Sort(partition) => {
                            sort::SortPartitionReader::<FeatureOrder>::open(partition, compression)
                                .map_err(PipelineError::from)
                                .and_then(|reader| {
                                    assemble_slot(
                                        order,
                                        reader,
                                        sort::partition_tile_range(partition.index),
                                        contract,
                                        gaps,
                                        fill_record,
                                        &tx,
                                        claims,
                                        &mut tile,
                                        opened,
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
                                assemble_slot(
                                    order,
                                    reader,
                                    (piece.start_tile, piece.end_tile),
                                    contract,
                                    gaps,
                                    fill_record,
                                    &tx,
                                    claims,
                                    &mut tile,
                                    opened,
                                )
                            })
                        }
                        UnionPartition::GapOnly { start, end } => {
                            gaps.items(*start, *end).and_then(|items| {
                                send_partition_batch(
                                    &tx,
                                    claims,
                                    PartitionBatch {
                                        order,
                                        batch_index: 0,
                                        is_last: true,
                                        features_read: fill_features(&items),
                                        max_tile_bytes: max_fill_run_tile_bytes(
                                            &items,
                                            fill_record,
                                        ),
                                        reader_ns: 0,
                                        items,
                                    },
                                )
                            })
                        }
                    };
                    if let Err(err) = result {
                        claims.stop_and_notify();
                        drop(tx.send(Err(err)));
                        break;
                    }
                }
                last_worker_exit_ns.fetch_max(
                    elapsed_ns(phase_started),
                    std::sync::atomic::Ordering::Relaxed,
                );
            });
        }
        drop(tx);

        let mut next_write = 0usize;
        let mut next_batch = 0usize;
        let mut current_partition_reader_ns = 0u64;
        // Spans batch, piece and partition edges: see `RunCopyCoalescer`.
        let mut runs = RunCopyCoalescer::default();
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
                // A batch at or behind the write position was already
                // drained or belongs to a retired slot: parking it would
                // hide a protocol fault until the end of the run.
                if (batch_order, batch_index) < (next_write, next_batch) {
                    return Err(PipelineError::internal(format!(
                        "assemble partition batch {batch_index} for partition {batch_order} \
                         arrived after the writer passed it"
                    )));
                }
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
                    max_tile_bytes = max_tile_bytes.max(batch.max_tile_bytes);
                    reader_total_ns += batch.reader_ns;
                    current_partition_reader_ns += batch.reader_ns;
                    for item in batch.items {
                        match item {
                            PartitionItem::Encoded(tile) => {
                                if let Some(run) = runs.take() {
                                    write_run(
                                        &mut tally,
                                        &mut pmtiles,
                                        ocean,
                                        &fill_payloads,
                                        run,
                                    )?;
                                }
                                current_partition_encoded +=
                                    std::mem::size_of::<EncodedTile>() + tile.compressed.len();
                                tally.write_encoded(&mut pmtiles, &tile)?;
                            }
                            PartitionItem::RunCopy {
                                tile_id,
                                run_length,
                                payload,
                            } => {
                                if let Some(run) = runs.push(RunCopy {
                                    tile_id,
                                    run_length,
                                    payload,
                                }) {
                                    write_run(
                                        &mut tally,
                                        &mut pmtiles,
                                        ocean,
                                        &fill_payloads,
                                        run,
                                    )?;
                                }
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
            if let Some(run) = runs.take() {
                write_run(&mut tally, &mut pmtiles, ocean, &fill_payloads, run)?;
            }
            writer_end_ns = elapsed_ns(phase_started);
            Ok(())
        })();

        // Wake waiting workers and disconnect active senders on writer exit.
        claims.stop_and_notify();
        drop(rx);
        writer_result
    });
    scope_result?;
    // The scope has joined every worker, so the maximum is final.
    let writer_tail_ns = writer_end_ns
        .saturating_sub(last_worker_exit_ns.load(std::sync::atomic::Ordering::Relaxed));

    let state = claims.progress.lock().map_err(|_| {
        PipelineError::internal("assemble write progress lock poisoned".to_string())
    })?;
    crate::telemetry::emit_counter_usize("assemble_parked_bytes_hwm", state.max_parked_bytes);
    crate::telemetry::emit_counter_usize("assemble_partition_encoded_max", max_partition_encoded);
    crate::telemetry::emit_counter_u64("assemble_writer_tail_ns", writer_tail_ns);

    Ok(AssembleCore {
        features_read,
        pmtiles,
        tally,
        max_tile_bytes,
        reader_ns: reader_max_ns,
        reader_total_ns,
        partition_workers: worker_count,
        partition_count,
    })
}

/// Encoded payload bytes a worker gathers before handing a chunk to the
/// writer. Small, so the head slot's tiles reach the writer while the slot
/// is still being read; the park budget, not this, bounds queued output.
const CHUNK_ENCODED_BYTES: usize = 1 << 20;
/// Encoded tiles per chunk. Artifact run copies planned between them ride
/// along uncounted: each is a fixed-size descriptor, charged when sent.
const CHUNK_ITEMS: usize = 4096;
/// Raw tile storage a worker keeps between tiles. One fat tile does not pin
/// its size in the worker for the rest of the run.
const TILE_KEEP_BYTES: usize = 4 << 20;

/// One order slot, read and encoded on the worker that claimed it.
///
/// The worker owns the slot's merge cursors and, tile by tile, drains the
/// tile's records into its one-tile buffer (the single copy: the layer
/// model borrows every record of the tile at once, while each merge source
/// holds only its current record), encodes and compresses it, and gathers
/// the result into a small chunk. A chunk is planned against the artifact
/// and sent once it reaches `CHUNK_ENCODED_BYTES` or `CHUNK_ITEMS`; the
/// final chunk goes after the merge reports end of input and closes the
/// slot's artifact range, so a slot always ends with exactly one `is_last`
/// message, even when every tile encoded to nothing. There is no encoder
/// thread and no rayon here: parallelism is the worker count, which is
/// what lets merge concurrency scale with cores. The trade is that the
/// tiles of one slot no longer encode concurrently with its reads, which is
/// why hot partitions split into small pieces.
///
/// On an error the unsent chunk is dropped and the run fails; earlier
/// chunks may already be written to the partial file, which `write_to`
/// never publishes.
#[allow(clippy::too_many_arguments)]
fn assemble_slot<'a>(
    order: usize,
    mut reader: sort::SortPartitionReader<FeatureOrder>,
    tile_range: (u64, u64),
    contract: TileContract,
    gaps: &GapSources<'_>,
    fill_record: &[u8],
    tx: &mpsc::Sender<PartitionResult<'a>>,
    claims: &'a ClaimGate,
    tile: &mut RawBatch,
    opened: std::time::Instant,
) -> Result<(), PipelineError> {
    let mut chunk = SlotChunk::default();
    add_reader_elapsed(&mut chunk.reader_ns, opened);
    let artifact = gaps.artifact;
    check_contract(contract, artifact)?;
    // For a whole partition this is its tile range; for a piece, the piece's
    // sub-range - gap filling covers exactly this span, so pieces of one
    // partition tile-partition its artifact and fill coverage too.
    let mut gap_cursor = GapCursor {
        next: tile_range.0,
        end: tile_range.1,
    };
    let mut fill_cursor = FillCursor::starting_at(gaps.fills, tile_range.0);
    let mut batch_index = 0usize;
    loop {
        let read_started = std::time::Instant::now();
        let Some(first) = reader.peek_key() else {
            add_reader_elapsed(&mut chunk.reader_ns, read_started);
            break;
        };
        let tile_id = first.tile();
        tile.recycle(TILE_KEEP_BYTES);
        tile.begin_tile(tile_id)?;
        let mut tile_bytes = 0usize;
        while let Some(key) = reader.peek_key().filter(|key| key.tile() == tile_id) {
            let layer = record_layer(key)?;
            let (_, range) = reader
                .next_into(tile.bytes_mut())?
                .ok_or_else(|| PipelineError::internal("sort merge lost a peeked record"))?;
            tile_bytes += 32 + range.len();
            tile.push_feature_range(layer, key.rank(), range)?;
            chunk.features_read += 1;
        }
        let fills = append_fills(tile, gaps.fills, &mut fill_cursor, tile_id, fill_record)?;
        chunk.features_read += u64::from(fills);
        tile_bytes += fill_tile_bytes(fills, fill_record);
        add_reader_elapsed(&mut chunk.reader_ns, read_started);
        chunk.max_tile_bytes = chunk.max_tile_bytes.max(32 + tile_bytes);

        if let Some(encoded) = encode_pending_tile(&tile.tile(0), contract, artifact)? {
            chunk.encoded_bytes += encoded.compressed.len();
            chunk.tiles.push(encoded);
        }
        if chunk.encoded_bytes >= CHUNK_ENCODED_BYTES || chunk.tiles.len() >= CHUNK_ITEMS {
            let batch = chunk.take(
                order,
                batch_index,
                false,
                gaps,
                &mut gap_cursor,
                fill_record,
            )?;
            send_partition_batch(tx, claims, batch)?;
            batch_index += 1;
        }
    }
    // End of input is confirmed: the final chunk closes the slot.
    let batch = chunk.take(order, batch_index, true, gaps, &mut gap_cursor, fill_record)?;
    send_partition_batch(tx, claims, batch)
}

/// The output a worker has gathered for its slot since the last send.
#[derive(Default)]
struct SlotChunk {
    tiles: Vec<EncodedTile>,
    encoded_bytes: usize,
    features_read: u64,
    max_tile_bytes: usize,
    reader_ns: u64,
}

impl SlotChunk {
    /// Plan the gathered tiles against the gap sources and empty the chunk.
    fn take(
        &mut self,
        order: usize,
        batch_index: usize,
        is_last: bool,
        gaps: &GapSources<'_>,
        cursor: &mut GapCursor,
        fill_record: &[u8],
    ) -> Result<PartitionBatch, PipelineError> {
        let chunk = std::mem::take(self);
        let items = plan_gap_items(gaps, cursor, chunk.tiles, is_last)?;
        Ok(PartitionBatch {
            order,
            batch_index,
            is_last,
            features_read: chunk.features_read + fill_features(&items),
            max_tile_bytes: chunk
                .max_tile_bytes
                .max(max_fill_run_tile_bytes(&items, fill_record)),
            reader_ns: chunk.reader_ns,
            items,
        })
    }
}

#[cfg(test)]
fn encode_partition_output(
    contract: TileContract,
    meta: &PartitionBatchMeta,
    pending_tiles: &RawBatch,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
    gap_cursor: &mut GapCursor,
) -> Result<PartitionBatch, PipelineError> {
    let encoded_tiles = encode_partition_batch(pending_tiles, contract, artifact)?;
    let gaps = GapSources {
        artifact,
        fills: &FillSpans::EMPTY,
    };
    let items = plan_gap_items(&gaps, gap_cursor, encoded_tiles, meta.is_last)?;
    Ok(PartitionBatch {
        order: meta.order,
        batch_index: meta.batch_index,
        is_last: meta.is_last,
        features_read: meta.features_read,
        max_tile_bytes: meta.max_tile_bytes,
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
    gap_cursor: &mut GapCursor,
) -> Result<(), PipelineError> {
    let batch = encode_partition_output(contract, meta, pending_tiles, artifact, gap_cursor)?;
    tx.send(Ok(batch))
        .map_err(|_| PipelineError::failed("assemble partition receiver stopped"))
}

/// Every sort partition, plus a gap-only slot for each partition range with
/// no sort records that the artifact or the computed fills reach.
fn partition_union<'a>(
    partitions: &'a [sort::SortPartition<FeatureOrder>],
    gaps: &GapSources<'_>,
) -> Vec<UnionPartition<'a>> {
    if gaps.artifact.is_none() && gaps.fills.is_empty() {
        return partitions.iter().map(UnionPartition::Sort).collect();
    }
    let mut by_index = std::collections::BTreeMap::new();
    for partition in partitions {
        by_index.insert(partition.index, partition);
    }
    let mut union = Vec::new();
    for index in 0..sort::SORT_PARTITIONS {
        let (start, end) = sort::partition_tile_range(index);
        if let Some(partition) = by_index.get(&index) {
            union.push(UnionPartition::Sort(partition));
        } else if gaps.meets(start, end) {
            union.push(UnionPartition::GapOnly { start, end });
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

#[allow(clippy::cast_possible_truncation)]
fn elapsed_ns(since: std::time::Instant) -> u64 {
    since.elapsed().as_nanos() as u64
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
                payload: RunPayload::Artifact(crate::archive::BlobRef {
                    offset: 0,
                    length: 1_000,
                }),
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
                max_tile_bytes: 0,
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
        let error = assemble_slot(
            0,
            source,
            sort::partition_tile_range(partition.index),
            contract,
            &GapSources {
                artifact: None,
                fills: &FillSpans::EMPTY,
            },
            &[],
            &tx,
            &claims,
            &mut RawBatch::default(),
            std::time::Instant::now(),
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
        for compression in [
            sort::ChunkCompression::None,
            sort::ChunkCompression::Lz4,
            sort::ChunkCompression::Snappy,
        ] {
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
            assert_eq!(
                target.record_bytes(),
                whole_bytes,
                "record bytes are decoded bytes under every codec"
            );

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

    #[test]
    fn bucket_cuts_snap_to_the_nearest_edge_with_records_on_both_sides() {
        // A lone occupied bucket cannot be cut, wherever it sits.
        assert!(choose_bucket_cuts(&[0, 0, 90, 0], 1, MAX_PIECES).is_none());
        assert!(choose_bucket_cuts(&[90, 0, 0, 0], 1, MAX_PIECES).is_none());
        // 1% early, 99% in the final bucket: the edge after the crossing
        // bucket is the range end, so only the edge before it can cut.
        assert_eq!(
            choose_bucket_cuts(&[1, 0, 0, 99], 50, MAX_PIECES),
            Some(vec![0, 1, 4])
        );
        // One heavy early bucket: no record-empty tail piece.
        assert_eq!(
            choose_bucket_cuts(&[1, 98, 0, 1], 25, MAX_PIECES),
            Some(vec![0, 1, 2, 4])
        );
        // An even spread cuts at the quantiles; ties go to the lower edge.
        assert_eq!(
            choose_bucket_cuts(&[10, 10, 10, 10], 20, MAX_PIECES),
            Some(vec![0, 2, 4])
        );
        assert_eq!(choose_bucket_cuts(&[1, 2, 1], 2, 2), Some(vec![0, 1, 3]));
        // Cuts never land inside a run of empty buckets twice.
        assert_eq!(
            choose_bucket_cuts(&[5, 0, 0, 5], 1, MAX_PIECES),
            Some(vec![0, 1, 4])
        );
    }
}
