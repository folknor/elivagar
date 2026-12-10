//! Way dispatch: a dispatcher thread admits whole way blocks into rayon
//! under a count ceiling and a raw-byte budget, each task builds its block's
//! pin input and processes its ways, in one walk, into a task-local
//! accumulator whose records
//! all leave through the spill coalescer, and a drain thread owns the way
//! index and the merged record tally for the duration.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::emit::{
    EmitCtx, FeatureGeometry, LineEmitScratch, PointEmitScratch, PolygonEmitScratch, emit_match,
};
use crate::geometry::{self, projection::Point};
use crate::node_index::{LatLonE7, NodeId, NodeStoreReader};
use crate::pipeline::PipelineError;
use crate::resources::WayAdmission;
use crate::shortbread::{self, OsmGeomType, Tags};
use crate::sort::{FeatureOrder, RecordTally, SpillCoalescer};
use crate::telemetry::{BUSY, WAIT, wait_span};
use crate::tiling::ZoomRange;
use crate::way_index::{WayId, WayIndexWriter};
use pbfhogg::Way;

use super::super::boundary_prescan::BoundaryWayMeta;
use super::super::relations::SpillRecordSink;
use super::super::stats::{FanoutStats, MissingRefStatsAtomic};
use super::extent::CoordinateExtent;
use super::input::{WayBlock, WayMembers};
use super::plans::{BlockPins, MembersForBlock, PinSource, block_pins, fill_mask_from_pin_bitmap};

/// Per-task accumulator flush threshold. Small, because a flush is a memcpy
/// into the spill coalescer, not a chunk-file write.
const WAY_ACC_FLUSH_BYTES: usize = 8 * 1024 * 1024;

/// How many bytes of queued member coordinates a task gathers before
/// charging them to its admission ticket: batched so the shared admission
/// lock is taken a few times per block, not once per member way.
const PUT_CHARGE_BATCH_BYTES: usize = 1024 * 1024;

/// Counters the way phase updates from many tasks and phase12 reads once.
#[derive(Default)]
pub(super) struct WayCounters {
    /// High-water mark of admitted raw bytes (block, pin set and queued
    /// member coordinates).
    pub(super) inflight_hwm: AtomicUsize,
    pub(super) ways: AtomicU64,
    pub(super) members_marked: AtomicU64,
    pub(super) pins_marked: AtomicU64,
    /// The first way-task failure. A task that fails records it here and
    /// stops; later tasks see it and skip their block. Read once the
    /// dispatch has finished.
    failure: std::sync::Mutex<Option<PipelineError>>,
}

impl WayCounters {
    fn lock_failure(&self) -> std::sync::MutexGuard<'_, Option<PipelineError>> {
        // Poisoning cannot lose a recorded failure: the slot is only written
        // under the lock and never panics there.
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record_failure(&self, err: PipelineError) {
        self.lock_failure().get_or_insert(err);
    }

    fn failed(&self) -> bool {
        self.lock_failure().is_some()
    }

    pub(super) fn take_failure(&self) -> Option<PipelineError> {
        self.lock_failure().take()
    }
}

/// Everything a way task reads, shared by reference across the pool.
pub(super) struct WayDispatchConfig {
    pub(super) node_reader: Option<Arc<NodeStoreReader>>,
    pub(super) boundary_way_meta: BoundaryWayMeta,
    pub(super) pin_source: PinSource,
    pub(super) locations_on_ways: bool,
    pub(super) admission: WayAdmission,
    pub(super) window: ZoomRange,
    pub(super) profile: shortbread::Profile,
    pub(super) fanout_caps: [Option<std::num::NonZeroU32>; shortbread::Layer::count()],
    pub(super) polygon_simplify_factor: f64,
    pub(super) sort_chunk_budget: usize,
    pub(super) spill: Arc<SpillCoalescer<FeatureOrder>>,
    pub(super) missing_ref_stats: Arc<MissingRefStatsAtomic>,
    pub(super) counters: Arc<WayCounters>,
}

/// What the drain hands back once the last task result is written.
pub(super) struct WayDrained {
    pub(super) way_index: WayIndexWriter,
    /// Applied to the sort writer, which never leaves the router.
    pub(super) tally: RecordTally,
    pub(super) features: u64,
    pub(super) fanout: FanoutStats,
    pub(super) extent: CoordinateExtent,
    /// Set by the first way index write failure; the writer is poisoned.
    index_failed: bool,
}

/// The running dispatcher and drain. Dropping it without
/// [`WayDispatch::finish`] (an error return) still closes the block channel
/// and joins both threads, so a failed run has stopped writing chunks and way
/// index entries before it returns.
pub(super) struct WayDispatch {
    block_tx: Option<std::sync::mpsc::SyncSender<WayBlock>>,
    dispatcher: Option<std::thread::JoinHandle<()>>,
    drain: Option<std::thread::JoinHandle<WayDrained>>,
}

impl WayDispatch {
    pub(super) fn spawn(cfg: WayDispatchConfig, way_index: WayIndexWriter) -> Self {
        let (block_tx, block_rx) = std::sync::mpsc::sync_channel::<WayBlock>(1);
        // Every send holds an admission ticket, as does every queued result.
        // Give the channel room for all tickets so sending cannot tie up a
        // rayon worker waiting for the drain.
        let (result_tx, result_rx) =
            std::sync::mpsc::sync_channel::<AdmittedWayResult>(cfg.admission.max_inflight);

        // The dispatcher takes cfg; the drain keeps its own failure handle.
        let counters = Arc::clone(&cfg.counters);
        let dispatcher = std::thread::spawn(move || dispatch(&cfg, &block_rx, result_tx));

        let drain = std::thread::spawn(move || {
            let mut drained = WayDrained {
                way_index,
                tally: RecordTally::default(),
                features: 0,
                fanout: FanoutStats::new(),
                extent: CoordinateExtent::default(),
                index_failed: false,
            };
            while let Ok(result) = result_rx.recv() {
                let _busy = wait_span(&BUSY.phase12_drain);
                drain_way_task_result(result, &mut drained, &counters);
            }
            drained
        });

        Self {
            block_tx: Some(block_tx),
            dispatcher: Some(dispatcher),
            drain: Some(drain),
        }
    }

    /// Forward one way block; blocks while the dispatcher waits for
    /// admission (backpressure on the ordered consumer).
    ///
    /// The dispatcher holds its receiver until this side closes the channel:
    /// way task failures go to `WayCounters` and the loop keeps receiving.
    /// A closed channel therefore means the dispatcher thread panicked, and
    /// panicking here surfaces that bug under either panic strategy; it is
    /// not an input or I/O outcome with an exit class.
    pub(super) fn send(&self, block: WayBlock) {
        let _wait = wait_span(&WAIT.way_block_send);
        self.block_tx
            .as_ref()
            .expect("way dispatch already finished")
            .send(block)
            .expect("way dispatcher thread panicked");
    }

    /// Close the block channel, let every admitted task finish, then take
    /// back the drain's resources. The dispatcher owns the only result sender
    /// outside the tasks, so its exit is what ends the drain.
    pub(super) fn finish(mut self) -> WayDrained {
        drop(self.block_tx.take());
        self.dispatcher
            .take()
            .expect("way dispatcher already joined")
            .join()
            .expect("way dispatcher thread panicked");
        self.drain
            .take()
            .expect("way drain already joined")
            .join()
            .expect("way drain thread panicked")
    }
}

impl Drop for WayDispatch {
    fn drop(&mut self) {
        drop(self.block_tx.take());
        if let Some(handle) = self.dispatcher.take() {
            drop(handle.join());
        }
        if let Some(handle) = self.drain.take() {
            drop(handle.join());
        }
    }
}

/// The way-phase admission control: a count ceiling (primary) and a raw-byte
/// budget (safety net against individually huge blocks; see the default's
/// comment in `crate::resources`). Only the dispatcher waits for capacity.
/// The task adds its pin set and queued member coordinates without waiting,
/// so in-flight bytes can overshoot the budget, and the drain releases the
/// ticket after consuming the result. Discarding work also drops its ticket.
struct Admission {
    inflight: std::sync::Mutex<(usize, usize)>,
    cvar: std::sync::Condvar,
    max_inflight: usize,
    budget: usize,
    counters: Arc<WayCounters>,
}

impl Admission {
    fn new(admission: WayAdmission, counters: Arc<WayCounters>) -> Self {
        Self {
            inflight: std::sync::Mutex::new((0, 0)),
            cvar: std::sync::Condvar::new(),
            max_inflight: admission.max_inflight,
            budget: admission.budget,
            counters,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (usize, usize)> {
        // No code panics while holding this lock, so poisoning can only come
        // from an unrelated unwind; the counts stay consistent either way.
        self.inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait for capacity for a block of `cost` bytes. Always admit the first
    /// block, since a single block can exceed the byte budget.
    fn claim(self: &Arc<Self>, cost: usize) -> Ticket {
        let _wait = wait_span(&WAIT.way_budget);
        let mut guard = self
            .cvar
            .wait_while(self.lock(), |&mut (count, bytes)| {
                count >= self.max_inflight || (count > 0 && bytes + cost > self.budget)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 += 1;
        guard.1 += cost;
        self.counters
            .inflight_hwm
            .fetch_max(guard.1, Ordering::Relaxed);
        Ticket {
            admission: Arc::clone(self),
            bytes: cost,
        }
    }
}

/// One block's share of the in-flight count and bytes, through result drain.
struct Ticket {
    admission: Arc<Admission>,
    bytes: usize,
}

impl Ticket {
    /// Account bytes learned inside a task without waiting: blocking a rayon
    /// task on the budget condvar can deadlock the pool (every thread
    /// waiting, no completions to free budget).
    fn add(&mut self, bytes: usize) {
        let mut guard = self.admission.lock();
        guard.1 += bytes;
        self.bytes += bytes;
        self.admission
            .counters
            .inflight_hwm
            .fetch_max(guard.1, Ordering::Relaxed);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut guard = self.admission.lock();
        guard.0 -= 1;
        guard.1 -= self.bytes;
        self.admission.cvar.notify_one();
    }
}

/// The dispatcher loop. Per-way preparation happens inside the spawned task,
/// not here: this loop is the pipeline stage the ordered consumer blocks
/// behind (way_block_send), so any serial work here rate-limits the whole PBF
/// read. Measured on germany locations when per-way plans were still built
/// here: 26.9s of serial plan build - half of phase12. The admission claim
/// therefore uses the block's decompressed size alone; the task adds its pin
/// set and its queued member coordinates without waiting (bounded overshoot:
/// at most max_inflight tasks' additions escape the wait). Admission starts
/// at decoded blocks rather than compressed frames; see the `phase12`
/// module doc for why one block scheduler was not built.
fn dispatch(
    cfg: &WayDispatchConfig,
    block_rx: &std::sync::mpsc::Receiver<WayBlock>,
    result_tx: std::sync::mpsc::SyncSender<AdmittedWayResult>,
) {
    let admission = Arc::new(Admission::new(cfg.admission, Arc::clone(&cfg.counters)));
    let acc_flush_bytes = cfg.sort_chunk_budget.min(WAY_ACC_FLUSH_BYTES);
    rayon::in_place_scope(|s| {
        while let Ok(way_block) = block_rx.recv() {
            let block_cost = way_block.block.decompressed_size();
            let ticket = admission.claim(block_cost);
            let tx = result_tx.clone();
            s.spawn(move |_| {
                run_way_task(cfg, ticket, way_block, acc_flush_bytes, &tx);
            });
        }
    });
    // Dropped after every task's clone: the drain's recv() returns Err and
    // it exits.
    drop(result_tx);
}

/// One block's task: build its pin input, then in one walk over its ways
/// resolve each way's membership and refs and process it, and ship the
/// residual. The pin set and queued member coordinates are added to the
/// task's admission ticket.
fn run_way_task(
    cfg: &WayDispatchConfig,
    mut ticket: Ticket,
    way_block: WayBlock,
    acc_flush_bytes: usize,
    tx: &std::sync::mpsc::SyncSender<AdmittedWayResult>,
) {
    // The run is already failing: nothing this block emits would be kept.
    if cfg.counters.failed() {
        return;
    }
    let members = match &way_block.members {
        WayMembers::Injected(members) => MembersForBlock::Bitmap(members.bitmap()),
        WayMembers::Plan(needed_ways) => MembersForBlock::Set(needed_ways),
    };
    let mut acc = WayAcc::new(&cfg.spill, acc_flush_bytes);
    // Summed across rayon workers, not a serial stage: read
    // phase12_block_pins_ns as thread-time. The pre-pass decodes refs into
    // the same scratch each way later uses.
    let pins_busy = wait_span(&BUSY.phase12_block_pins);
    let pins = block_pins(&way_block.block, cfg.pin_source, &mut acc.refs);
    drop(pins_busy);
    ticket.add(pins.estimate_bytes());

    let ctx = WayCtx {
        node_reader: cfg.node_reader.as_deref(),
        window: cfg.window,
        profile: cfg.profile,
        missing_ref_stats: &cfg.missing_ref_stats,
        fanout_caps: &cfg.fanout_caps,
        polygon_simplify_factor: cfg.polygon_simplify_factor,
        pins: &pins,
        boundary_way_meta: &cfg.boundary_way_meta,
        locations_on_ways: cfg.locations_on_ways,
    };
    // Tag pairs borrow the block, so the scratch is block-scoped: it lives
    // for this task's ways and dies before the block drops.
    let mut tag_buf = Vec::new();
    let mut way_pos = 0usize;
    let mut marked = 0u64;
    // Member coordinates queued for the way index, charged to the ticket in
    // batches as they accumulate so the dispatcher sees them while the task
    // still runs; the drain releases them with the ticket.
    let mut uncharged_put_bytes = 0usize;
    // Routed by its exact kind set (`routed_kind`), the block holds ways
    // alone. They are walked in the order the injected bitmap, the decode
    // count and the pin pre-pass index them.
    for way in way_block.block.groups().flat_map(|group| group.ways()) {
        // Every way advances the position, empty and skipped ones too.
        let is_member = members.is_member(way_pos, way.id());
        way_pos += 1;
        marked += u64::from(is_member);
        let puts_before = acc.way_puts.len();
        let outcome = match process_way_into(&way, is_member, &ctx, &mut acc, &mut tag_buf) {
            Ok(outcome) => outcome,
            Err(err) => {
                cfg.counters.record_failure(err);
                return;
            }
        };
        // Enriched PBFs may omit untagged node elements, so every way's
        // inline coordinates bound the extract, independently of tags and
        // matching. A way that reached coordinate resolution included them
        // there, from the one decode; the rest are read for extent alone.
        if cfg.locations_on_ways && !outcome.extent_included {
            for location in way.node_locations() {
                match location_e7(way.id(), &location) {
                    Ok(e7) => acc.location_extent.include(e7.lat, e7.lon),
                    Err(err) => {
                        cfg.counters.record_failure(err);
                        return;
                    }
                }
            }
        }
        if let Some(put) = acc.way_puts.get(puts_before) {
            uncharged_put_bytes += put.3.capacity() * std::mem::size_of::<LatLonE7>();
            if uncharged_put_bytes >= PUT_CHARGE_BATCH_BYTES {
                ticket.add(uncharged_put_bytes);
                uncharged_put_bytes = 0;
            }
        }
        cfg.counters
            .pins_marked
            .fetch_add(outcome.pins_marked, Ordering::Relaxed);
    }
    ticket.add(
        uncharged_put_bytes
            + acc.way_puts.capacity() * std::mem::size_of::<(WayId, i64, i64, Vec<LatLonE7>)>(),
    );
    cfg.counters
        .ways
        .fetch_add(way_pos as u64, Ordering::Relaxed);
    cfg.counters
        .members_marked
        .fetch_add(marked, Ordering::Relaxed);
    // The acc dies with the task: residual records flush to the shared
    // coalescer, way_index puts and the tally ship through the drain. Accs
    // deliberately do NOT outlive their task - a phase-lifetime acc pool
    // ratcheted each acc's scratch capacity (sink burst, pyramid, overlay
    // engine buffers) to the worst feature it ever saw: 24 accs x ~770 MB =
    // 18.5 GB of phase12 anon at NA scale, page-cache eviction, and a 2M
    // major-fault storm in the relation tail. Scratch reuse across the ~4000
    // ways WITHIN a block is where the de-churn win lives; reuse across
    // blocks bought nothing measurable.
    //
    // The bulk of the record volume drains through the shared spill
    // coalescer instead of funneling through the drain thread's serial
    // sort_writer pushes - measured on germany locations: 12.3 GB of records
    // through one thread, 141s of tasks blocked on way_result_send behind it.
    drop(pins);
    drop(tag_buf);
    drop(way_block);
    let result = acc.finish();
    let _wait = wait_span(&WAIT.way_result_send);
    // A closed result channel means the drain is gone, which only
    // happens when its thread panicked; that panic surfaces at its join.
    drop(tx.send(AdmittedWayResult {
        result,
        _ticket: ticket,
    }));
}

struct AdmittedWayResult {
    result: WayTaskResult,
    // Keep the block, pin and member-coordinate charge while the drain owns
    // the queued coordinates. Field order drops those clones first if the
    // result is discarded.
    _ticket: Ticket,
}

/// What a finished task ships to the drain. It carries no records: every
/// record left through the spill coalescer when the acc finished.
struct WayTaskResult {
    count: u64,
    tally: RecordTally,
    fanout: FanoutStats,
    way_puts: Vec<(WayId, i64, i64, Vec<LatLonE7>)>,
    location_extent: CoordinateExtent,
}

/// A task-local accumulator: the record sink plus scratch reused across the
/// ways of one block.
struct WayAcc<'a> {
    sink: SpillRecordSink<'a>,
    fanout: FanoutStats,
    way_puts: Vec<(WayId, i64, i64, Vec<LatLonE7>)>,
    location_extent: CoordinateExtent,
    /// Per-way scratch, reused across the block's ways: the way's refs,
    /// a non-member's resolved coordinates (a member's move into its put
    /// instead), its DP pin mask and its projected points.
    refs: Vec<i64>,
    coords: Vec<LatLonE7>,
    pin_mask: Vec<bool>,
    merc: Vec<Point>,
    point_emit: PointEmitScratch,
    line_emit: LineEmitScratch,
    polygon_emit: PolygonEmitScratch,
}

impl<'a> WayAcc<'a> {
    fn new(spill: &'a SpillCoalescer<FeatureOrder>, threshold: usize) -> Self {
        Self {
            sink: SpillRecordSink::new(spill, threshold),
            fanout: FanoutStats::new(),
            way_puts: Vec::new(),
            location_extent: CoordinateExtent::default(),
            refs: Vec::new(),
            coords: Vec::new(),
            pin_mask: Vec::new(),
            merc: Vec::new(),
            point_emit: PointEmitScratch::new(),
            line_emit: LineEmitScratch::new(),
            polygon_emit: PolygonEmitScratch::new(),
        }
    }

    /// Flush the residual records and keep only the totals, so no interface
    /// can hand records past the coalescer.
    fn finish(self) -> WayTaskResult {
        let tally = self.sink.finish();
        WayTaskResult {
            count: tally.total_records,
            tally,
            fanout: self.fanout,
            way_puts: self.way_puts,
            location_extent: self.location_extent,
        }
    }
}

/// Fold one task result into the drain's state. The first way index write
/// failure poisons the writer - a put can fail between its data and offset
/// writes - so it is recorded in `counters` and every later put, in this
/// result and the rest, is skipped. The drain keeps receiving, so no task
/// meets a closed channel; `Router::finish` takes the failure before the
/// writer is ever finalized.
#[hotpath::measure]
fn drain_way_task_result(
    admitted: AdmittedWayResult,
    drained: &mut WayDrained,
    counters: &WayCounters,
) {
    let result = admitted.result;
    drained.extent.merge(result.location_extent);
    if !drained.index_failed {
        for (way_id, first_ref, last_ref, coords_e7) in result.way_puts {
            if let Err(err) = drained
                .way_index
                .put(way_id, first_ref, last_ref, &coords_e7)
            {
                counters.record_failure(PipelineError::io("way index write failed", err));
                drained.index_failed = true;
                break;
            }
        }
    }
    drained.tally.merge(&result.tally);
    drained.fanout.merge(&result.fanout);
    drained.features += result.count;
}

/// The per-run inputs `process_way_into` reads for every way.
pub(super) struct WayCtx<'a> {
    pub(super) node_reader: Option<&'a NodeStoreReader>,
    pub(super) window: ZoomRange,
    pub(super) profile: shortbread::Profile,
    pub(super) missing_ref_stats: &'a MissingRefStatsAtomic,
    pub(super) fanout_caps: &'a [Option<std::num::NonZeroU32>; shortbread::Layer::count()],
    pub(super) polygon_simplify_factor: f64,
    pub(super) pins: &'a BlockPins,
    pub(super) boundary_way_meta: &'a BoundaryWayMeta,
    /// Inline coordinates bound the extract (see `run_way_task`).
    pub(super) locations_on_ways: bool,
}

/// What processing one way reports back to its task's walk.
pub(super) struct WayOutcome {
    /// Vertices pinned for DP.
    pub(super) pins_marked: u64,
    /// Whether the way's inline coordinates were decoded and folded into the
    /// accumulator's extent; when not, the walk reads them for extent alone.
    pub(super) extent_included: bool,
}

/// An inline way location in E7. pbfhogg refuses one whose exact value does
/// not fit `i32` (an offset or granularity driving it out of range).
fn location_e7(
    way_id: i64,
    location: &pbfhogg::WayNodeLocation,
) -> Result<LatLonE7, PipelineError> {
    let refuse = |e| {
        PipelineError::input(format!(
            "unrepresentable inline location on PBF way {way_id}"
        ))
        .with_cause(e)
    };
    Ok(LatLonE7::new(
        location.decimicro_lat().map_err(refuse)?,
        location.decimicro_lon().map_err(refuse)?,
    ))
}

/// Process one way into a task-local accumulator.
///
/// `is_member` says whether the way belongs to a shortbread-matched
/// multipolygon or boundary relation (injected bitmap or relation plan).
/// `tag_buf` is the caller's per-block scratch: its pairs borrow the block,
/// so it cannot outlive it, but it spares each tagged way its own
/// allocation whenever its tags fit the capacity an earlier way left.
#[hotpath::measure]
// cognitive_complexity is visible only without the hotpath feature, whose
// measure macro re-wraps the body.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
fn process_way_into<'block>(
    way: &Way<'block>,
    is_member: bool,
    ctx: &WayCtx<'_>,
    acc: &mut WayAcc<'_>,
    tag_buf: &mut Vec<(&'block str, &'block str)>,
) -> Result<WayOutcome, PipelineError> {
    const SKIPPED: WayOutcome = WayOutcome {
        pins_marked: 0,
        extent_included: false,
    };
    let way_id = way.id();
    let boundary_way_meta = ctx.boundary_way_meta;
    // Resolve every tag before matching anything: a bad tag after a valid
    // one fails the way with nothing emitted. A valid prefix may stay in the
    // scratch on error; the next way clears it first.
    // pbfhogg resolves each referenced string-table index to text. Matching
    // the decoded text handles duplicate entries at different indices.
    // Block construction has validated every tag index.
    tag_buf.clear();
    tag_buf.extend(way.tags());
    if tag_buf.is_empty() && !is_member && !boundary_way_meta.contains_key(&way_id) {
        return Ok(SKIPPED);
    }
    // Refs are decoded only for a way that can emit or is a member: the
    // untagged ways skipped above never need them (block construction has
    // already validated their arrays, and their extent is read by the walk).
    acc.refs.clear();
    acc.refs.extend(way.refs());
    let node_refs: &[i64] = &acc.refs;
    let tag_helper = Tags::new(tag_buf.as_slice());
    let boundary = boundary_way_meta.get(&way_id).copied();
    // Members are always resolved (a relation reads their geometry back), so the
    // both-geom pre-filter is only worth computing for non-members, where it
    // gates the early return. A way with boundary metadata can match with no
    // tags of its own, so it skips the filter too. Matching reads only the
    // tags and the geometry type, so a probe's result is the match for its
    // type and is kept; the type the way actually has is decided below from
    // its node identity and resolved geometry, and a type the short-circuit left unprobed
    // is matched then. A way whose first and last refs differ can never be
    // a ring (closure is node identity), so it is probed as an open way only.
    // A way refused here never resolves its refs, so the missing-ref
    // counters count only ways that could emit.
    let source_closed = node_refs.len() > 1 && node_refs.first() == node_refs.last();
    let mut closed_probe = None;
    let mut open_probe = None;
    if !is_member && boundary.is_none() && !source_closed {
        let open = shortbread::match_element(&tag_helper, OsmGeomType::OpenWay, None, ctx.profile);
        if open.is_empty() {
            return Ok(SKIPPED);
        }
        open_probe = Some(open);
    } else if !is_member && boundary.is_none() {
        let closed =
            shortbread::match_element(&tag_helper, OsmGeomType::ClosedWay, None, ctx.profile);
        let possible_feature = if closed.is_empty() {
            let open =
                shortbread::match_element(&tag_helper, OsmGeomType::OpenWay, None, ctx.profile);
            let admitted = !open.is_empty();
            open_probe = Some(open);
            admitted
        } else {
            true
        };
        closed_probe = Some(closed);
        if !possible_feature {
            return Ok(SKIPPED);
        }
    }

    // Coordinates resolve into a fresh vector for a member, which moves into
    // its way-index put, and into the task's reused scratch otherwise.
    let mut member_coords: Vec<LatLonE7> = Vec::new();
    let target: &mut Vec<LatLonE7> = if is_member {
        &mut member_coords
    } else {
        acc.coords.clear();
        &mut acc.coords
    };
    // `resolved_node_refs` is positionally aligned with the coordinates: the
    // refs whose coordinates survived resolution, duplicates included. When
    // every ref resolved (the inline path always, the raw path nearly
    // always) it is the way's own ref slice; the raw path materialises an
    // owned subsequence only from its first miss.
    let resolved_node_refs: std::borrow::Cow<'_, [i64]> = if let Some(nr) = ctx.node_reader {
        target.reserve(node_refs.len());
        let mut resolved_refs: Option<Vec<i64>> = None;
        for (i, &id) in node_refs.iter().enumerate() {
            if let Some(coord) = nr.get_coord_id(NodeId::new(id)) {
                target.push(coord);
                if let Some(refs) = resolved_refs.as_mut() {
                    refs.push(id);
                }
            } else if resolved_refs.is_none() {
                resolved_refs = Some(node_refs[..i].to_vec());
            }
        }
        match resolved_refs {
            None => std::borrow::Cow::Borrowed(node_refs),
            Some(refs) => {
                ctx.missing_ref_stats
                    .record_way_missing_nodes(node_refs.len() - refs.len());
                // A member's coordinates are queued for the way index
                // until drained; do not hold capacity for the misses.
                if is_member {
                    target.shrink_to_fit();
                }
                std::borrow::Cow::Owned(refs)
            }
        }
    } else {
        // The way's one decode of its inline locations: the extent takes
        // each coordinate here, so the walk does not read them again (see
        // `WayOutcome::extent_included`).
        let locations = way.node_locations();
        target.reserve(locations.size_hint().0);
        if ctx.locations_on_ways {
            let extent = &mut acc.location_extent;
            for loc in locations {
                let e7 = location_e7(way_id, &loc)?;
                extent.include(e7.lat, e7.lon);
                target.push(e7);
            }
        } else {
            for loc in locations {
                target.push(location_e7(way_id, &loc)?);
            }
        }
        // pbfhogg accepts a way with refs and no location arrays at all
        // (block construction refuses only a partial or mismatched run).
        // Its geometry is unresolvable, like the raw path's missing refs,
        // and is counted the same way rather than dropped unseen.
        if target.is_empty() && !node_refs.is_empty() {
            ctx.missing_ref_stats
                .record_way_missing_nodes(node_refs.len());
        }
        std::borrow::Cow::Borrowed(node_refs)
    };
    let skipped = WayOutcome {
        pins_marked: 0,
        extent_included: ctx.node_reader.is_none(),
    };

    if target.is_empty() {
        return Ok(skipped);
    }
    // A member's coordinates move into its way-index put, whether or not
    // the way emits anything itself, and are read back from there; a
    // non-member reads them from the scratch.
    let coords_e7: &[LatLonE7] = if is_member {
        let len = member_coords.len();
        acc.way_puts.push((
            WayId::new(way_id),
            resolved_node_refs[0],
            resolved_node_refs[len - 1],
            member_coords,
        ));
        &acc.way_puts.last().expect("way put just pushed").3
    } else {
        &acc.coords
    };

    // Closure is node identity, as in Planetiler's OSM reader: the way's
    // source endpoints are one node, both survived resolution, and their
    // coordinates agree (inline location arrays carry one location per
    // occurrence, so a repeated id is not proof of one location). Distinct
    // endpoint nodes that merely share a location are an open way: no fill,
    // no `area` tag reading, and a line simplified with both ends kept.
    // `line_closed` is that identity test; a way is a ring, matched and
    // measured as `ClosedWay`, when it also has the four points a ring needs.
    // A shorter identity-closed way stays an open match whose line still
    // simplifies as a cycle.
    //
    // Reading the way's own `area` tag follows source closure alone, the
    // first and last refs being one node (Planetiler's `isClosed`), so a
    // way too short to be a ring, or whose endpoints did not resolve, still
    // loses its lines to `area=yes`.
    let line_closed = match (
        node_refs.first(),
        node_refs.last(),
        resolved_node_refs.first(),
        resolved_node_refs.last(),
    ) {
        (Some(first), Some(last), Some(resolved_first), Some(resolved_last)) => {
            node_refs.len() >= 2
                && first == last
                && resolved_first == first
                && resolved_last == last
                && coords_e7.len() >= 2
                && coords_e7.first() == coords_e7.last()
        }
        _ => false,
    };
    let is_closed = line_closed && coords_e7.len() >= 4;
    let geom_type = if is_closed {
        OsmGeomType::ClosedWay
    } else {
        OsmGeomType::OpenWay
    };
    // The tag-only probes match a ring and a source-open way; a source-closed
    // way that is no ring is neither and matches here. The open probe stays a
    // sound admission filter for it: with no boundary metadata the area tag
    // only removes open-way hits. That is also why the open probe cannot be
    // reused here: it ran without source closure, so it never applied the
    // way's own `area` tag, and reusing it would emit lines for `area=yes`.
    // Such a way can match three times (empty ring probe, open probe, this
    // match), and a ring whose closed probe was empty also ran the open
    // probe for nothing. Removing those was judged not worth it on no
    // evidence of volume; reopen on a count of discarded matcher calls that
    // is material, and probe with source closure set if so.
    let probe = if is_closed {
        closed_probe
    } else if source_closed {
        None
    } else {
        open_probe
    };
    let hits = probe.unwrap_or_else(|| {
        shortbread::match_way(&tag_helper, geom_type, source_closed, boundary, ctx.profile)
    });

    if hits.is_empty() {
        return Ok(skipped);
    }

    #[allow(clippy::cast_sign_loss)]
    let osm_id = way_id as u64;
    // Cleared before the resize, so no bit survives from an earlier way: a
    // way without a pin bitmap must read all false.
    acc.pin_mask.clear();
    acc.pin_mask.resize(coords_e7.len(), false);
    let preserve_vertex_mask: &mut [bool] = &mut acc.pin_mask;
    match ctx.pins {
        BlockPins::Injected => {
            // Not input-reachable, so a release assert rather than a
            // refusal: injected pins require LocationsOnWays
            // (`detect_injected_features`), so there is no node reader and
            // the coordinates are the way's own location arrays. pbfhogg's
            // block construction refuses a way whose non-empty location
            // arrays disagree with its ref count, and a way with none
            // returned above on empty coordinates. The pin bitmap was
            // checked against the ref count at decode
            // (`scan_ways` in `input.rs`), so the mask fill below stays in
            // bounds.
            assert_eq!(
                coords_e7.len(),
                node_refs.len(),
                "injected shared-node pins coordinates/ref count mismatch for way {}: {} coords, {} refs",
                way.id(),
                coords_e7.len(),
                node_refs.len(),
            );
            // An absent bitmap means no pinned vertex: pbfhogg's injector
            // writes field 20 only for a way with at least one bit set, so
            // the all-false mask is the way's pin set, not a gap.
            if let Some(bitmap) = way.shared_node_pins() {
                fill_mask_from_pin_bitmap(bitmap, preserve_vertex_mask);
            }
        }
        // Membership by id in the block's shared set is the per-way rule;
        // see `BlockPins::BlockLocal`.
        BlockPins::BlockLocal(shared) if !shared.is_empty() => {
            for (pinned, node_id) in preserve_vertex_mask
                .iter_mut()
                .zip(resolved_node_refs.iter())
            {
                *pinned = shared.contains(node_id);
            }
        }
        BlockPins::BlockLocal(_) => {}
    }
    #[allow(clippy::cast_possible_truncation)]
    let pins_marked = preserve_vertex_mask
        .iter()
        .filter(|&&pinned| pinned)
        .count() as u64;

    // Projection reads the E7 scratch rather than streaming the inline
    // locations into Mercator: a streaming fold for source-open ways would
    // be a second implementation of `lift_way`'s seam rule that must agree
    // with it bit for bit, to save one pass over a reused buffer.
    acc.merc.clear();
    acc.merc.extend(
        coords_e7
            .iter()
            .map(|coord| geometry::projection::project_e7(coord.lat, coord.lon)),
    );
    let lift = geometry::multipolygon::lift_way(coords_e7, &mut acc.merc, is_closed);

    // Injected pins are global: a closed way start shared by another way
    // occurs twice outside closure positions and is pinned. Block-local
    // detection cannot vouch for it.
    let mut line_start_required = is_closed && matches!(ctx.pins, BlockPins::BlockLocal(_));
    let mut crosses_seam = lift.crosses;
    let unrolled_points;
    let unrolled_pins;
    let (merc, pins, matches, closed) = if let Some(winding) = lift.winding {
        // A ring winding the world bounds no planar region, so its area,
        // fill and interior labels are undefined: those matches are refused
        // and counted, and the way draws as the open line it travels.
        let (matches, refused) = hits.finish_line_only();
        crate::telemetry::OSM_WAY
            .winding_interior_matches_refused
            .fetch_add(refused, std::sync::atomic::Ordering::Relaxed);
        let (mut points, mut mask) = (Vec::new(), Vec::new());
        geometry::multipolygon::unroll_winding(
            &acc.merc,
            preserve_vertex_mask,
            winding,
            line_start_required,
            &mut points,
            &mut mask,
        );
        unrolled_points = points;
        unrolled_pins = mask;
        // The unrolled line starts at the canonical vertex and its endpoints
        // differ by whole worlds, so it is an open line already in canonical
        // form, with the source start pinned in its mask.
        line_start_required = false;
        crosses_seam = false;
        (
            unrolled_points.as_slice(),
            unrolled_pins.as_slice(),
            matches,
            false,
        )
    } else {
        let merc = acc.merc.as_slice();
        let matches = if is_closed {
            hits.finish(|| geometry::polygon::area_sq_meters(merc))
        } else {
            hits.finish_without_area()
        };
        // A short identity-closed way is lifted open, so a seam crossing can
        // leave its lifted endpoints a world apart; it is then not a cycle.
        let closed = line_closed && crate::emit::line_is_closed(merc);
        (merc, &*preserve_vertex_mask, matches, closed)
    };

    {
        let emit_ctx = EmitCtx {
            window: ctx.window,
            fanout_caps: ctx.fanout_caps,
            polygon_simplify_factor: ctx.polygon_simplify_factor,
        };
        let mut records = acc.sink.feature();
        // Each match emits on its own, so a way with several line matches
        // (a named road: streets, street labels, maybe boundaries) repeats
        // quantization and DP per match. A way-local cache would be exact
        // (see the subdivision note in `emit_line_feature`) but was refused
        // on price: see that note for the measurement and reopen condition.
        // Polygon matches likewise quantize and normalize per match; that
        // sharing was refused on price too (see `emit_polygon_feature`).
        for m in &matches {
            emit_match(
                osm_id,
                FeatureGeometry::Way {
                    crosses_seam,
                    coords: merc,
                    pins,
                    line_start_required,
                    closed,
                    line: &mut acc.line_emit,
                    polygon: &mut acc.polygon_emit,
                    fanout: &mut acc.fanout,
                },
                m,
                &emit_ctx,
                &mut records,
                &mut acc.point_emit,
            )?;
        }
        records.record_fanout(&mut acc.fanout);
    }
    Ok(WayOutcome {
        pins_marked,
        ..skipped
    })
}

#[cfg(test)]
mod boundary_synthesis_tests {
    use super::super::super::boundary_prescan::{BoundaryWayMeta, fold_relation};
    use crate::shortbread::{self, AttrKey, AttrValue, Layer, OsmGeomType, Tags};
    use smallvec::SmallVec;

    /// The boundaries matches the way pipeline gets for way 42 under `meta`.
    fn synthesize<'a>(
        way_tags: &'a [(&'a str, &'a str)],
        meta: &BoundaryWayMeta,
    ) -> SmallVec<[shortbread::LayerMatch<'a>; 4]> {
        let mut matches = shortbread::match_element(
            &Tags::new(way_tags),
            OsmGeomType::OpenWay,
            meta.get(&42).copied(),
            shortbread::Profile::Shortbread1_0,
        )
        .finish_without_area();
        matches.retain(|m| m.layer == Layer::Boundaries);
        matches
    }

    fn admin_level(m: &shortbread::LayerMatch) -> i64 {
        for a in &m.attrs {
            if a.key() == AttrKey::AdminLevel
                && let AttrValue::Int(n) = a.value()
            {
                return *n;
            }
        }
        panic!("expected an admin_level int attribute");
    }

    fn bool_attr(m: &shortbread::LayerMatch, key: &str) -> bool {
        for a in &m.attrs {
            if a.key().name() == key
                && let AttrValue::Bool(b) = a.value()
            {
                return *b;
            }
        }
        panic!("expected a {key} bool attribute");
    }

    #[test]
    fn shared_member_takes_min_admin_level() {
        let mut meta = BoundaryWayMeta::default();
        fold_relation(
            &Tags::new(&[
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", "2"),
            ]),
            [42],
            shortbread::Profile::Shortbread1_0,
            &mut meta,
        );
        fold_relation(
            &Tags::new(&[
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", "4"),
            ]),
            [42],
            shortbread::Profile::Shortbread1_0,
            &mut meta,
        );
        let matches = synthesize(&[], &meta);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].layer, Layer::Boundaries);
        assert_eq!(admin_level(&matches[0]), 2, "min of the two relations");
        assert_eq!(matches[0].min_zoom, 0);
    }

    #[test]
    fn untagged_member_synthesizes_match() {
        let mut meta = BoundaryWayMeta::default();
        fold_relation(
            &Tags::new(&[
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", "2"),
            ]),
            [42],
            shortbread::Profile::Shortbread1_0,
            &mut meta,
        );
        // Way carries no admin tags of its own: the member must still emit.
        let matches = synthesize(&[], &meta);
        assert_eq!(matches.len(), 1);
        assert_eq!(admin_level(&matches[0]), 2);
    }

    #[test]
    fn maritime_comes_from_way_own_tags() {
        let mut meta = BoundaryWayMeta::default();
        fold_relation(
            &Tags::new(&[
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", "2"),
            ]),
            [42],
            shortbread::Profile::Shortbread1_0,
            &mut meta,
        );
        let matches = synthesize(&[("natural", "coastline")], &meta);
        assert_eq!(matches.len(), 1);
        assert!(
            bool_attr(&matches[0], "maritime"),
            "maritime from way-own natural=coastline"
        );
        assert_eq!(admin_level(&matches[0]), 2);
    }

    #[test]
    fn independent_admin_and_disputed_parentage() {
        let mut meta = BoundaryWayMeta::default();
        fold_relation(
            &Tags::new(&[
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", "2"),
            ]),
            [42],
            shortbread::Profile::Shortbread1_0,
            &mut meta,
        );
        fold_relation(
            &Tags::new(&[("type", "boundary"), ("boundary", "disputed")]),
            [42],
            shortbread::Profile::Shortbread1_0,
            &mut meta,
        );
        let matches = synthesize(&[], &meta);
        assert_eq!(matches.len(), 1);
        assert_eq!(admin_level(&matches[0]), 2);
        assert!(
            bool_attr(&matches[0], "disputed"),
            "disputed OR'd from the disputed parent"
        );
    }

    #[test]
    fn no_meta_and_no_own_tags_synthesizes_nothing() {
        let meta = BoundaryWayMeta::default();
        assert!(synthesize(&[("highway", "residential")], &meta).is_empty());
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn queued_way_puts_hold_admission_until_drained() {
        let counters = Arc::new(WayCounters::default());
        let admission = Arc::new(Admission::new(
            WayAdmission {
                budget: 64,
                max_inflight: 1,
                node_workers: 1,
            },
            Arc::clone(&counters),
        ));
        let mut ticket = admission.claim(32);
        ticket.add(32);

        let dir = crate::SCRATCH.dir(
            module_path!(),
            "queued_way_puts_hold_admission_until_drained",
        );
        let mut drained = WayDrained {
            way_index: WayIndexWriter::create(&dir).expect("way index"),
            tally: RecordTally::default(),
            features: 0,
            fanout: FanoutStats::new(),
            extent: CoordinateExtent::default(),
            index_failed: false,
        };
        let way_id = WayId::new(7);
        let coords = [LatLonE7::new(10, 20), LatLonE7::new(30, 40)];
        let result = WayTaskResult {
            count: 0,
            tally: RecordTally::default(),
            fanout: FanoutStats::new(),
            way_puts: vec![(way_id, 0, 0, coords.to_vec())],
            location_extent: CoordinateExtent::default(),
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let queued = AdmittedWayResult {
            result,
            _ticket: ticket,
        };
        assert!(tx.send(queued).is_ok());
        assert_eq!(*admission.lock(), (1, 64));
        let queued = rx.recv().expect("queued result");
        assert_eq!(*admission.lock(), (1, 64));

        drain_way_task_result(queued, &mut drained, &counters);
        assert_eq!(*admission.lock(), (0, 0));
        let index = drained
            .way_index
            .finish_writing()
            .expect("finish way index");
        assert_eq!(
            index
                .get(way_id)
                .expect("read way")
                .expect("indexed way")
                .coords,
            coords
        );
    }
}

#[cfg(test)]
mod spill_tests {
    use super::*;
    use crate::shortbread::Layer;
    use crate::sort::{ChunkCompression, LayerZoom, SortWriter};

    #[test]
    fn one_way_spills_before_the_accumulator_finishes() {
        let mut builder = pbfhogg::block_builder::BlockBuilder::new();
        builder.add_way_with_locations(
            7,
            [("highway", "residential")],
            &[1, 2],
            &[(10_000_000, 10_000_000), (10_005_000, 10_005_000)],
            None,
        );
        let bytes = builder.take().expect("build block").expect("way block");
        let block = pbfhogg::PrimitiveBlock::from_vec(bytes.to_vec()).expect("decode block");
        let Some(pbfhogg::Element::Way(way)) = block.elements().next() else {
            panic!("expected a way");
        };
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "one_way_spills_before_the_accumulator_finishes",
        );
        let writer =
            SortWriter::<FeatureOrder>::new(&dir, 1, ChunkCompression::None).expect("sort writer");
        let spill = SpillCoalescer::<FeatureOrder>::new(writer.chunk_sink(), 1);
        let mut acc = WayAcc::new(&spill, 1);
        let ctx = WayCtx {
            node_reader: None,
            window: ZoomRange::new(13, 14).expect("zoom range"),
            profile: shortbread::Profile::Shortbread1_0,
            missing_ref_stats: &MissingRefStatsAtomic::default(),
            fanout_caps: &[None; Layer::count()],
            polygon_simplify_factor: 1.0,
            pins: &BlockPins::BlockLocal(rustc_hash::FxHashSet::default()),
            boundary_way_meta: &BoundaryWayMeta::default(),
            locations_on_ways: true,
        };
        let outcome =
            process_way_into(&way, true, &ctx, &mut acc, &mut Vec::new()).expect("emit way");
        // The one inline decode fed the extent.
        assert!(outcome.extent_included);
        assert_eq!(acc.location_extent.min_lat_e7, 10_000_000);
        assert_eq!(acc.location_extent.max_lat_e7, 10_005_000);
        assert_eq!(acc.location_extent.min_lon_e7, 10_000_000);
        assert_eq!(acc.location_extent.max_lon_e7, 10_005_000);
        assert_eq!(
            writer.chunk_count(),
            2,
            "one record per zoom must already be spilled"
        );
        let result = acc.finish();
        assert_eq!(result.count, 2);
        assert_eq!(result.way_puts.len(), 1);
        assert_eq!(spill.finish().expect("spill paths").len(), 2);
        for zoom in 13..=14 {
            let at = LayerZoom::new(Layer::Streets, zoom).expect("streets zoom");
            assert_eq!(result.fanout.sum_tiles[at], 1);
        }
    }
}
