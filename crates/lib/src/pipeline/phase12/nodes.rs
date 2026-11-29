//! Node workers: store puts, tagged-node feature emission and data-extent
//! tracking, fed whole node blocks by the router.
//!
//! The two constructors are the two legal shapes. The raw path runs exactly
//! ONE worker owning the sorted or flat node store, because the store needs
//! sequential put order (the raw path's ordered source guarantees block order
//! end to end). Locations mode runs a small pool with no store: an unordered
//! source and per-worker sinks make node work order-free. Records flow to the
//! shared spill coalescer, so workers never own the sort writer.

use crate::emit::{EmitCtx, FeatureGeometry, PointEmitScratch, RecordSink, emit_match};
use crate::geometry;
use crate::node_index::{LatLonE7, NodeId, NodeStore};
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

/// What the node workers hand back when joined, merged over the pool.
#[derive(Default)]
pub(super) struct NodeOutcome {
    /// The raw path's store, returned by its single worker.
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
        if worker.node_store.is_some() {
            self.node_store = worker.node_store;
        }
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

/// Running node workers. Dropping it without [`NodeWorkers::join`] (an error
/// return) still closes the channel and waits for every worker, so a failed
/// run has stopped appending to the spill coalescer before it returns.
pub(super) struct NodeWorkers {
    tx: Option<std::sync::mpsc::SyncSender<PrimitiveBlock>>,
    handles: Vec<std::thread::JoinHandle<NodeWorker>>,
}

impl NodeWorkers {
    /// The raw path: one worker, owning the node store.
    pub(super) fn stored(
        store: NodeStore,
        spill: &std::sync::Arc<SpillCoalescer<FeatureOrder>>,
        window: ZoomRange,
    ) -> Self {
        Self::spawn(vec![Some(store)], spill, window)
    }

    /// Locations mode: a pool of `count` storeless workers.
    pub(super) fn inline(
        count: usize,
        spill: &std::sync::Arc<SpillCoalescer<FeatureOrder>>,
        window: ZoomRange,
    ) -> Self {
        Self::spawn(
            std::iter::repeat_with(|| None).take(count).collect(),
            spill,
            window,
        )
    }

    fn spawn(
        stores: Vec<Option<NodeStore>>,
        spill: &std::sync::Arc<SpillCoalescer<FeatureOrder>>,
        window: ZoomRange,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<PrimitiveBlock>(NODE_BLOCK_CHANNEL_CAP);
        let shared_rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let handles = stores
            .into_iter()
            .map(|node_store| {
                let rx = std::sync::Arc::clone(&shared_rx);
                let spill = std::sync::Arc::clone(spill);
                std::thread::spawn(move || {
                    let mut worker = NodeWorker::new(node_store, window);
                    worker.run(&rx, &spill);
                    worker
                })
            })
            .collect();
        Self {
            tx: Some(tx),
            handles,
        }
    }

    /// Every worker holds the shared receiver until this side closes the
    /// channel: a typed failure is kept in the worker, which keeps draining.
    /// A closed channel therefore means every worker panicked, and panicking
    /// here surfaces that bug under either panic strategy; it is not an
    /// input or I/O outcome with an exit class.
    pub(super) fn send(&self, block: PrimitiveBlock) {
        let _wait = wait_span(&WAIT.node_block_send);
        self.tx
            .as_ref()
            .expect("node workers already joined")
            .send(block)
            .expect("node worker thread panicked");
    }

    /// Close the channel, wait for every worker, and merge what they return
    /// into `outcome`. The first worker failure, in join order, is returned
    /// once every worker has stopped.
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

/// One node worker's state, handed back when it is joined.
struct NodeWorker {
    node_store: Option<NodeStore>,
    window: ZoomRange,
    node_count: u64,
    features_emitted: u64,
    extent: CoordinateExtent,
    sink: RecordSink,
    /// Point scratch reused across nodes; every push rebuilds it.
    point: PointEmitScratch,
    /// The first failure. Once set the worker stops storing and emitting but
    /// keeps draining its channel, so the router's send never meets a closed
    /// channel and mistakes the failure for a panic.
    failure: Option<PipelineError>,
}

impl NodeWorker {
    fn new(node_store: Option<NodeStore>, window: ZoomRange) -> Self {
        Self {
            node_store,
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
        rx: &std::sync::Mutex<std::sync::mpsc::Receiver<PrimitiveBlock>>,
        spill: &SpillCoalescer<FeatureOrder>,
    ) {
        loop {
            // Take the lock only to receive; blocks are processed lock-free so
            // pool siblings pull work concurrently.
            let received = {
                let guard = rx.lock().expect("node worker receiver lock");
                guard.recv()
            };
            let Ok(block) = received else { break };
            if self.failure.is_some() {
                continue;
            }
            let _busy = wait_span(&BUSY.phase12_node_blocks);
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
            let mut tag_buf = Vec::new();
            for element in block.elements_skip_metadata() {
                if self.failure.is_some() {
                    break;
                }
                let handled = match element {
                    Element::DenseNode(node) => self.handle(
                        node.id(),
                        node.decimicro_lat(),
                        node.decimicro_lon(),
                        node.tags_checked(),
                        &mut tag_buf,
                    ),
                    Element::Node(node) => self.handle(
                        node.id(),
                        node.decimicro_lat(),
                        node.decimicro_lon(),
                        node.tags_checked(),
                        &mut tag_buf,
                    ),
                    // The block was routed by its group labels, which name
                    // only each group's first element (see `routed_kind`).
                    _ => Err(foreign_element_error(BlockKind::Nodes)),
                };
                if let Err(err) = handled {
                    self.failure = Some(err);
                }
            }
            if self.sink.bytes() >= NODE_SINK_FLUSH_BYTES {
                spill.append(&mut self.sink.records, &mut self.sink.payload);
            }
        }
        spill.seal(
            std::mem::take(&mut self.sink.records),
            std::mem::take(&mut self.sink.payload),
        );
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
        if let Some(ns) = self.node_store.as_mut() {
            ns.put_coord_id(NodeId::new(id), LatLonE7::new(lat_e7, lon_e7))?;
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
