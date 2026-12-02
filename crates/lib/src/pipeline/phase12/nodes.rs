//! Node workers: store writes, tagged-node feature emission and data-extent
//! tracking, fed whole node blocks by the router.
//!
//! The two constructors are the two legal shapes, and both run a pool.
//! Locations mode has no store, so node work is order-free. The raw path
//! builds the sorted or flat node store, which must see nodes in file order;
//! there each worker turns its block into a [`NodeSegment`] and an ordered
//! assembler applies the segments by the sequence number the router gave
//! each block. The assembler's work follows chunks, not nodes (see
//! `node_index`), so no single worker touches every node: one store-owning
//! worker used to, and on raw denmark it was busy 2.85 s of a 6.7 s phase12
//! while the router waited 2.84 s to hand it blocks (sidecar 672b1f84).
//! Records flow to the shared spill coalescer, so workers never own the sort
//! writer.

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use crate::emit::{EmitCtx, FeatureGeometry, PointEmitScratch, RecordSink, emit_match};
use crate::geometry;
use crate::node_index::{LatLonE7, NodeId, NodeSegment, NodeSegmentBuilder, NodeStore};
use crate::pipeline::PipelineError;
use crate::shortbread::{self, OsmGeomType, Tags};
use crate::sort::{FeatureOrder, RecordTally, SpillCoalescer};
use crate::telemetry::{BUSY, WAIT, wait_span};
use crate::tiling::ZoomRange;
use pbfhogg::{Element, PrimitiveBlock};

use super::extent::CoordinateExtent;
use super::input::{BlockKind, foreign_element_error};

const NODE_SINK_FLUSH_BYTES: usize = 8 * 1024 * 1024;
const NODE_BLOCK_CHANNEL_CAP: usize = 16;
/// Raw path: blocks admitted but not yet applied, per worker. Bounds the
/// assembler's reorder buffer when the block at its head is slow.
const ORDERED_CREDITS_PER_WORKER: usize = 4;

/// What the node workers hand back when joined, merged over the pool.
#[derive(Default)]
pub(super) struct NodeOutcome {
    /// The raw path's store, returned by its assembler.
    pub(super) node_store: Option<NodeStore>,
    pub(super) node_count: u64,
    pub(super) features_emitted: u64,
    /// Applied to the sort writer once it is back from the way drain.
    pub(super) tally: Option<RecordTally>,
    pub(super) extent: CoordinateExtent,
}

impl NodeOutcome {
    /// Merge one joined worker; its failure, if any, is handed back.
    fn absorb(&mut self, worker: NodeWorker) -> Option<PipelineError> {
        self.node_count += worker.node_count;
        self.features_emitted += worker.features_emitted;
        match self.tally.as_mut() {
            Some(tally) => tally.merge(&worker.sink.tally),
            None => self.tally = Some(worker.sink.tally),
        }
        self.extent.merge(worker.extent);
        worker.failure
    }
}

/// What the raw path's router waits on before admitting a block.
enum Credit {
    /// A block retired from the assembler, freeing its place in the window.
    Slot,
    /// A worker is unwinding. Its block may never retire, so the router must
    /// stop waiting for one and fail the run.
    WorkerPanicked,
}

/// One block's segment and the first error its worker met, if any.
struct BlockResult {
    segment: NodeSegment,
    error: Option<PipelineError>,
}

/// Applies the raw path's segments in block order.
struct Assembler {
    store: NodeStore,
    next: u64,
    ready: BTreeMap<u64, BlockResult>,
    /// The first failure in block order. Later blocks still retire, without
    /// being applied, so the router's credits keep flowing until it joins.
    failure: Option<PipelineError>,
    credits: Sender<Credit>,
}

impl Assembler {
    /// File `seq`'s result and apply every block now contiguous with the
    /// applied prefix. A block's segment goes in before its worker's error
    /// is reported: the segment holds exactly the nodes before that error
    /// (the failing node too when its put came first), and the store checks
    /// the seam to the previous block before anything in it.
    fn publish(&mut self, seq: u64, result: BlockResult) {
        self.ready.insert(seq, result);
        while let Some(result) = self.ready.remove(&self.next) {
            self.next += 1;
            if self.failure.is_none() {
                let applied = self
                    .store
                    .apply_segment(result.segment)
                    .map_err(PipelineError::from);
                self.failure = applied.err().or(result.error);
            }
            // The router holds the receiver until the workers are joined;
            // after that nothing waits on a credit.
            drop(self.credits.send(Credit::Slot));
        }
    }
}

/// Tells the router when a raw-path worker unwinds. It holds its own sender,
/// so it never needs the assembler's lock, which the panic may have
/// poisoned; the credit channel is unbounded, so it never blocks.
struct PanicNotice(Sender<Credit>);

impl Drop for PanicNotice {
    fn drop(&mut self) {
        if std::thread::panicking() {
            drop(self.0.send(Credit::WorkerPanicked));
        }
    }
}

/// The raw path's admission side of the ordered assembler.
struct Ordered {
    assembler: Arc<Mutex<Assembler>>,
    credits: Receiver<Credit>,
    next_seq: u64,
}

/// Running node workers. Dropping it without [`NodeWorkers::join`] (an error
/// return) still closes the channel and waits for every worker, so a failed
/// run has stopped appending to the spill coalescer before it returns.
pub(super) struct NodeWorkers {
    tx: Option<std::sync::mpsc::SyncSender<(u64, PrimitiveBlock)>>,
    handles: Vec<std::thread::JoinHandle<NodeWorker>>,
    ordered: Option<Ordered>,
}

impl NodeWorkers {
    /// The raw path: a pool of `count` workers building `store` through the
    /// ordered assembler.
    pub(super) fn stored(
        store: NodeStore,
        count: usize,
        spill: &Arc<SpillCoalescer<FeatureOrder>>,
        window: ZoomRange,
    ) -> Self {
        let count = count.max(1);
        let (credit_tx, credit_rx) = std::sync::mpsc::channel();
        for _ in 0..count * ORDERED_CREDITS_PER_WORKER {
            drop(credit_tx.send(Credit::Slot));
        }
        let builders: Vec<_> = (0..count).map(|_| store.segment_builder()).collect();
        let assembler = Arc::new(Mutex::new(Assembler {
            store,
            next: 0,
            ready: BTreeMap::new(),
            failure: None,
            credits: credit_tx.clone(),
        }));
        let workers = builders
            .into_iter()
            .map(|builder| {
                let notice = PanicNotice(credit_tx.clone());
                let ordered = OrderedWorker {
                    builder,
                    assembler: Arc::clone(&assembler),
                };
                (Some(ordered), Some(notice))
            })
            .collect();
        let mut workers = Self::spawn(workers, spill, window);
        workers.ordered = Some(Ordered {
            assembler,
            credits: credit_rx,
            next_seq: 0,
        });
        workers
    }

    /// Locations mode: a pool of `count` storeless workers.
    pub(super) fn inline(
        count: usize,
        spill: &Arc<SpillCoalescer<FeatureOrder>>,
        window: ZoomRange,
    ) -> Self {
        Self::spawn(
            std::iter::repeat_with(|| (None, None))
                .take(count)
                .collect(),
            spill,
            window,
        )
    }

    fn spawn(
        workers: Vec<(Option<OrderedWorker>, Option<PanicNotice>)>,
        spill: &Arc<SpillCoalescer<FeatureOrder>>,
        window: ZoomRange,
    ) -> Self {
        let (tx, rx) =
            std::sync::mpsc::sync_channel::<(u64, PrimitiveBlock)>(NODE_BLOCK_CHANNEL_CAP);
        let shared_rx = Arc::new(Mutex::new(rx));
        let handles = workers
            .into_iter()
            .map(|(ordered, notice)| {
                let rx = Arc::clone(&shared_rx);
                let spill = Arc::clone(spill);
                std::thread::spawn(move || {
                    let _notice = notice;
                    let mut worker = NodeWorker::new(ordered, window);
                    worker.run(&rx, &spill);
                    worker
                })
            })
            .collect();
        Self {
            tx: Some(tx),
            handles,
            ordered: None,
        }
    }

    /// Every worker holds the shared receiver until this side closes the
    /// channel: a typed failure is kept (in the worker, or the assembler on
    /// the raw path), and workers keep draining. A closed channel, or a
    /// panic notice on the raw path's credits, therefore means a worker
    /// panicked, and panicking here surfaces that bug under either panic
    /// strategy (the unwind drops `self`, which joins every worker); it is
    /// not an input or I/O outcome with an exit class.
    pub(super) fn send(&mut self, block: PrimitiveBlock) {
        let _wait = wait_span(&WAIT.node_block_send);
        let seq = match self.ordered.as_mut() {
            Some(ordered) => {
                match ordered.credits.recv() {
                    Ok(Credit::Slot) => {}
                    Ok(Credit::WorkerPanicked) | Err(_) => panic!("node worker thread panicked"),
                }
                let seq = ordered.next_seq;
                ordered.next_seq += 1;
                seq
            }
            None => 0,
        };
        self.tx
            .as_ref()
            .expect("node workers already joined")
            .send((seq, block))
            .expect("node worker thread panicked");
    }

    /// Close the channel, wait for every worker, and merge what they return
    /// into `outcome`. The first failure - in block order on the raw path,
    /// in join order otherwise - is returned once every worker has stopped.
    pub(super) fn join(mut self, outcome: &mut NodeOutcome) -> Result<(), PipelineError> {
        drop(self.tx.take());
        let _wait = wait_span(&WAIT.node_worker_join);
        // Join every worker before reporting a panic, so none is left
        // running when it propagates.
        let mut panicked = false;
        let mut failure = None;
        for handle in std::mem::take(&mut self.handles) {
            match handle.join() {
                Ok(worker) => {
                    if let Some(err) = outcome.absorb(worker) {
                        failure.get_or_insert(err);
                    }
                }
                Err(_) => panicked = true,
            }
        }
        assert!(!panicked, "node worker thread panicked");
        if let Some(ordered) = self.ordered.take() {
            let Ok(assembler) = Arc::try_unwrap(ordered.assembler) else {
                return Err(PipelineError::internal(
                    "node assembler still shared after its workers joined",
                ));
            };
            // Poisoned only by a worker panic, which the assert above
            // already surfaced.
            let Ok(assembler) = assembler.into_inner() else {
                return Err(PipelineError::internal("node assembler lock poisoned"));
            };
            if let Some(err) = assembler.failure {
                return Err(err);
            }
            if assembler.next != ordered.next_seq {
                return Err(PipelineError::internal(
                    "node assembler retired fewer blocks than were admitted",
                ));
            }
            outcome.node_store = Some(assembler.store);
        }
        failure.map_or(Ok(()), Err)
    }
}

impl Drop for NodeWorkers {
    fn drop(&mut self) {
        drop(self.tx.take());
        for handle in self.handles.drain(..) {
            // Error path only: the run is already failing, so a worker panic
            // here is not a second verdict worth aborting over.
            drop(handle.join());
        }
    }
}

/// A raw-path worker's segment builder and its way to the assembler.
struct OrderedWorker {
    builder: NodeSegmentBuilder,
    assembler: Arc<Mutex<Assembler>>,
}

/// One node worker's state, handed back when it is joined.
struct NodeWorker {
    ordered: Option<OrderedWorker>,
    window: ZoomRange,
    node_count: u64,
    features_emitted: u64,
    extent: CoordinateExtent,
    sink: RecordSink,
    /// Point scratch reused across nodes; every push rebuilds it.
    point: PointEmitScratch,
    /// Locations mode's first failure. Once set the worker stops emitting
    /// but keeps draining its channel, so the router's send never meets a
    /// closed channel and mistakes the failure for a panic. Raw-path
    /// failures go to the assembler with their block instead.
    failure: Option<PipelineError>,
}

impl NodeWorker {
    fn new(ordered: Option<OrderedWorker>, window: ZoomRange) -> Self {
        Self {
            ordered,
            window,
            node_count: 0,
            features_emitted: 0,
            extent: CoordinateExtent::default(),
            sink: RecordSink::new(),
            point: PointEmitScratch::new(),
            failure: None,
        }
    }

    fn run(
        &mut self,
        rx: &Mutex<std::sync::mpsc::Receiver<(u64, PrimitiveBlock)>>,
        spill: &SpillCoalescer<FeatureOrder>,
    ) {
        loop {
            // Take the lock only to receive; blocks are processed lock-free so
            // pool siblings pull work concurrently.
            let received = {
                let guard = rx.lock().expect("node worker receiver lock");
                guard.recv()
            };
            let Ok((seq, block)) = received else { break };
            // A raw-path block is always processed and published, even
            // after a failure, so the assembler's sequence has no holes.
            if self.failure.is_some() {
                continue;
            }
            let error = {
                let _busy = wait_span(&BUSY.phase12_node_blocks);
                self.process_block(&block).err()
            };
            match self.ordered.as_mut() {
                Some(ordered) => {
                    let result = BlockResult {
                        segment: ordered.builder.take(),
                        error,
                    };
                    ordered
                        .assembler
                        .lock()
                        .expect("node assembler lock")
                        .publish(seq, result);
                }
                None => self.failure = error,
            }
            if self.sink.bytes() >= NODE_SINK_FLUSH_BYTES {
                spill.append(&self.sink.records, &self.sink.payload);
                self.sink.clear_payload();
            }
        }
        spill.append(&self.sink.records, &self.sink.payload);
        self.sink.clear_payload();
    }

    /// Every node of one block, stopping at the first failure.
    fn process_block(&mut self, block: &PrimitiveBlock) -> Result<(), PipelineError> {
        // Metadata-skipping traversal: the worker reads ids, coordinates
        // and tags only, so the per-node DenseInfo decode is wasted work.
        // pbfhogg's `elements*` iterators visit a group's dense nodes
        // before its plain nodes, while `for_each_element` visits plain
        // first. Only a group holding both representations sees the
        // difference, and no known writer emits one. For such a group
        // the order decides whether the sorted store's strictly
        // increasing check accepts or refuses it (loud either way), and
        // under the unsafe flat index which of two same-id nodes wins
        // (input outside the distinct-id contract). Distinct-id input
        // gets the same stored coordinates, extent and features in
        // either order.
        // pbfhogg walks a dense group's packed keys_vals three times for the
        // tags consumed here: block validation, locating each node's slice,
        // and the checked iteration. Removing the slice walk (keeping the
        // validated run offsets) is a pbfhogg decoder change no profile has
        // priced; ask for it only on a node-phase profile showing slice
        // location material.
        let mut tag_buf = Vec::new();
        for element in block.elements_skip_metadata() {
            match element {
                Element::DenseNode(node) => self.handle(
                    node.id(),
                    node.decimicro_lat(),
                    node.decimicro_lon(),
                    node.tags_checked(),
                    &mut tag_buf,
                )?,
                Element::Node(node) => self.handle(
                    node.id(),
                    node.decimicro_lat(),
                    node.decimicro_lon(),
                    node.tags_checked(),
                    &mut tag_buf,
                )?,
                // The block was routed by its group labels, which name
                // only each group's first element (see `routed_kind`).
                _ => return Err(foreign_element_error(BlockKind::Nodes)),
            }
        }
        Ok(())
    }

    /// One node, dense or not: `Node` and `DenseNode` are distinct pbfhogg
    /// types with no shared trait, so the caller hands over the fields.
    ///
    /// `tag_buf` is the caller's per-block scratch: its pairs borrow the
    /// block, so it cannot outlive it, but it spares a tagged node its own
    /// allocation whenever its tags fit the capacity an earlier node left.
    fn handle<'block>(
        &mut self,
        id: i64,
        lat_e7: i32,
        lon_e7: i32,
        tags: impl Iterator<Item = pbfhogg::Result<(&'block str, &'block str)>>,
        tag_buf: &mut Vec<(&'block str, &'block str)>,
    ) -> Result<(), PipelineError> {
        self.node_count += 1;
        // The store write comes first, as it always has: a node refused by
        // the store fails before its tags are read.
        if let Some(ordered) = self.ordered.as_mut() {
            ordered
                .builder
                .push(NodeId::new(id), LatLonE7::new(lat_e7, lon_e7))?;
        }
        self.extent.include(lat_e7, lon_e7);

        // Resolve every tag before matching anything: a bad tag after a valid
        // one fails the node with nothing emitted. A valid prefix may stay in
        // the scratch on error; the next node clears it first.
        tag_buf.clear();
        for tag in tags {
            tag_buf.push(tag.map_err(|e| {
                PipelineError::input(format!("invalid tags on PBF node {id}")).with_cause(e)
            })?);
        }
        if tag_buf.is_empty() {
            return Ok(());
        }
        // Records go straight into the worker's arena. An emit error can
        // leave part of this node in the sink, but a worker failure fails
        // phase12 before the coalescer finishes or a checkpoint is saved, so
        // those records never reach assembly or a resume.
        #[allow(clippy::cast_sign_loss)]
        let n = process_node(
            id as u64,
            lat_e7,
            lon_e7,
            tag_buf,
            self.window,
            &mut self.sink,
            &mut self.point,
        )?;
        self.features_emitted += n;
        Ok(())
    }
}

#[hotpath::measure]
pub(super) fn process_node(
    osm_id: u64,
    lat_e7: i32,
    lon_e7: i32,
    tags: &[(&str, &str)],
    window: ZoomRange,
    sink: &mut RecordSink,
    point: &mut PointEmitScratch,
) -> Result<u64, PipelineError> {
    let tag_helper = Tags::new(tags);
    let hits = shortbread::match_element(&tag_helper, OsmGeomType::Node, None);
    if hits.is_empty() {
        return Ok(0);
    }
    let matches = hits.finish_without_area();

    let p = geometry::projection::project_e7(lat_e7, lon_e7);
    let ctx = EmitCtx {
        window,
        // Node rules emit points, so every fanout slot is uncapped.
        fanout_caps: &[None; shortbread::Layer::count()],
        polygon_simplify_factor: 1.0,
    };
    let mut count = 0;
    for m in &matches {
        count += emit_match(osm_id, FeatureGeometry::Node(&p), m, &ctx, sink, point)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::{Element, NodeWorker, PrimitiveBlock, ZoomRange};

    #[test]
    fn nodes_reject_bad_tag_indices_after_a_valid_tag() {
        // String table ["", "natural", "peak"]. Both nodes start with the
        // valid natural=peak tag, and their second value is out of range.
        let block = PrimitiveBlock::from_vec(
            b"\x0a\x11\x0a\x00\x0a\x07natural\x0a\x04peak\
              \x12\x10\x0a\x0e\x08\x02\x12\x02\x01\x01\x1a\x02\x02\x03\x40\x00\x48\x00\
              \x12\x12\x12\x10\x0a\x01\x04\x42\x01\x00\x4a\x01\x00\x52\x05\x01\x02\x01\x03\x00"
                .to_vec(),
        )
        .expect("the block parser checks tag array structure");
        let mut worker = NodeWorker::new(None, ZoomRange::new(0, 14).expect("valid zooms"));
        let mut elements = block.elements();
        let Some(Element::Node(node)) = elements.next() else {
            panic!("expected a plain node");
        };
        let Some(Element::DenseNode(dense)) = elements.next() else {
            panic!("expected a dense node");
        };
        let mut tag_buf = Vec::new();
        let plain = worker.handle(node.id(), 0, 0, node.tags_checked(), &mut tag_buf);
        let dense = worker.handle(dense.id(), 0, 0, dense.tags_checked(), &mut tag_buf);
        for result in [plain, dense] {
            let err = result.expect_err("partial tags must fail the run");
            assert_eq!(err.kind(), crate::ErrorKind::InputRefused);
            assert!(err.to_string().contains("invalid tags on PBF node"));
        }
        assert!(worker.sink.records.is_empty());
    }
}
