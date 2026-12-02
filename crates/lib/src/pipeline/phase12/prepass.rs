//! The relation prepass: a relations-only read run on its own thread at
//! phase start, producing the membership plan and boundary metadata the way
//! phase consumes.
//!
//! It lives with phase12 rather than with the relation tail
//! (`pipeline::relations`) because its consumer is the way phase: the tail
//! reads the finished way index, the prepass feeds the plans that build it.
//! It runs even when membership is injected, because boundary metadata comes
//! only from here.
//!
//! The relations it reads are read again by the main pass, and folding the
//! two into one relation-first plan (jobs kept from here, relation bodies
//! scheduled ahead of nodes) was weighed and not built: the prepass runs on
//! its own thread beside the node phase, and on the denmark raw and Norway
//! locations benches of 2026-11-29 it had finished before the first way
//! block (`prepass_join_wait_ns` 640 ns and 1.6 us). On that raw run the
//! node phase used 1.5 to 4 of 24 cores behind what was then a single
//! store-owning worker, so the prepass's duplicate decode of every blob ran
//! in idle capacity; its cost in contention there was not measured, and the
//! node phase now runs on a pool, so that capacity is no longer idle.
//!
//! On planet it is not hidden: planet locations builds at f117beb and later
//! still wait about 29 s at the first way block (`prepass_join_wait_ns`),
//! and the process-wide samples over that wait show physical reads climbing
//! about 67 GB at under half a core - consistent with this pass reading the
//! whole file. pbfhogg 0.6.0's pipelined reader reads every frame in full
//! and applies `BlobFilter` in the decode task: frames whose recognised
//! indexdata the filter rejects skip decompression and decoding, never the
//! I/O of their bodies, although that indexdata sits in the blob header
//! (frames without indexdata are decoded). pbfhogg's header walk and
//! indexdata types are crate-private, so elivagar cannot skip those bodies
//! itself without reimplementing pbfhogg's index format; the fix is a
//! pbfhogg filtered read that seeks past rejected bodies (filed in bz
//! against pbfhogg). Folding the boundary metadata into the main pass
//! instead would hold every way until the relations at the end of the file
//! are read, buffering them or re-reading and re-decoding the way frames,
//! against a prepass that with that fix reads only the relation frames.
//!
//! `BlobFilter` trusts blob index metadata, which is pbfhogg's index
//! contract. The main pass classifies by body, so a relation blob whose
//! index claims another kind would be skipped here and still accepted
//! there, leaving its boundary members without their metadata. The prepass
//! therefore counts every relation it folds, the main pass counts every
//! relation it routes, and the router refuses the run when they differ:
//! both read the same unchanged file and the prepass sees a subset of its
//! blobs, so equal counts mean no relation was skipped. The relation tail
//! does not depend on the index at all, since spilled relations replay the
//! frames the main pass classified by body.

use rustc_hash::FxHashSet;

use crate::shortbread::{self, Tags};
use pbfhogg::{BlobFilter, MemberId};

use super::super::boundary_prescan::{BoundaryWayMeta, fold_relation};
use super::super::relations::relation_tags;
use super::super::{PbfInput, PipelineError};

pub(super) struct RelationPlan {
    pub(super) needed_ways: FxHashSet<i64>,
    pub(super) boundary_way_meta: BoundaryWayMeta,
    /// Size of the union of `needed_ways` with the member ways of
    /// mp/boundary relations that FAIL the shortbread match - i.e. members
    /// of ALL type=multipolygon/boundary relations. This is exactly the set
    /// an enrichment-time producer with no shortbread knowledge would mark
    /// (superset semantics), so `superset_ways_count / needed_ways.len()`
    /// is the superset inflation factor. Count only; the set is transient.
    pub(super) superset_ways_count: usize,
    /// Every relation occurrence folded, for the router's completeness check
    /// against the relations the main pass routed.
    pub(super) relations_seen: u64,
}

type PrepassHandle = std::thread::JoinHandle<Result<RelationPlan, PipelineError>>;

/// The one-shot prepass thread. Joined at the first way block, or at the end
/// of the read when the input has no way blocks; dropping it unjoined (an
/// error return) still waits for the thread.
pub(super) struct Prepass {
    handle: Option<PrepassHandle>,
}

impl Prepass {
    /// `collect_members` is false under injected membership: only boundary
    /// metadata is gathered and `needed_ways` stays empty.
    pub(super) fn spawn(pbf: PbfInput, decode_threads: usize, collect_members: bool) -> Self {
        Self {
            handle: Some(std::thread::spawn(move || {
                // Timed here so a failed prepass still reports its span.
                let start = std::time::Instant::now();
                let plan = prepass_relation_plan(&pbf, decode_threads, collect_members);
                crate::telemetry::BusyCounter::PHASE12_PREPASS
                    .emit(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
                plan
            })),
        }
    }

    /// Wait for the plan. Panics if already joined.
    pub(super) fn join(&mut self) -> Result<RelationPlan, PipelineError> {
        join_handle(self.handle.take().expect("relation prepass already joined"))
    }

    /// Join the thread if no way block ever did, propagating its error; its
    /// relation count then, `None` if a way block already joined it.
    pub(super) fn finish(mut self) -> Result<Option<u64>, PipelineError> {
        match self.handle.take() {
            Some(handle) => join_handle(handle).map(|plan| Some(plan.relations_seen)),
            None => Ok(None),
        }
    }
}

fn join_handle(handle: PrepassHandle) -> Result<RelationPlan, PipelineError> {
    handle
        .join()
        .map_err(|_| PipelineError::internal("relation prepass thread panicked"))?
}

impl Drop for Prepass {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

#[hotpath::measure]
fn prepass_relation_plan(
    pbf: &PbfInput,
    decode_threads: usize,
    collect_members: bool,
) -> Result<RelationPlan, PipelineError> {
    let start = std::time::Instant::now();
    let reader = pbf
        .reader()
        .map_err(|e| PipelineError::failed("relation prepass: failed to open PBF").with_cause(e))?
        .with_blob_filter(BlobFilter::only_relations())
        .decode_threads(decode_threads);

    let mut needed_ways: FxHashSet<i64> = FxHashSet::default();
    let mut boundary_way_meta: BoundaryWayMeta = BoundaryWayMeta::default();
    // Members of ALL mp/boundary relations, shortbread match or not - what
    // an enrichment-time superset bitmap would contain. Only the count is
    // kept; the set is dropped before the plan is returned.
    let mut superset_ways: FxHashSet<i64> = FxHashSet::default();
    let mut matched_relations: u64 = 0;
    let mut relations_seen: u64 = 0;
    let blocks = reader.into_blocks_pipelined().map_err(|e| {
        PipelineError::failed("relation prepass: PBF pipeline start failed").with_cause(e)
    })?;
    for block_result in blocks {
        let block = block_result.map_err(|e| {
            PipelineError::failed("relation prepass: PBF read failed").with_cause(e)
        })?;
        for rel in block.groups().flat_map(|group| group.relations()) {
            relations_seen += 1;
            let tags = relation_tags(&rel)?;
            let tag_helper = Tags::new(&tags);
            // Boundary metadata deliberately has no type gate: canonical
            // Shortbread resolves boundary=administrative/disputed membership
            // regardless of the relation's type tag.
            fold_relation(
                &tag_helper,
                rel.members().filter_map(|member| match member.id {
                    MemberId::Way(way_id) => Some(way_id),
                    _ => None,
                }),
                &mut boundary_way_meta,
            );
            // Injected membership carries its own per-way bitmap, so the
            // member sets would only be dropped at the way phase.
            if !collect_members || !shortbread::is_area_relation(&tag_helper) {
                continue;
            }
            let matched = shortbread::area_relation_matches(&tag_helper).is_some();
            if matched {
                matched_relations += 1;
            }
            for member in rel.members() {
                if let MemberId::Way(way_id) = member.id {
                    superset_ways.insert(way_id);
                    if matched {
                        needed_ways.insert(way_id);
                    }
                }
            }
        }
    }
    needed_ways.shrink_to_fit();
    let superset_ways_count = superset_ways.len();
    drop(superset_ways);

    if collect_members {
        eprintln!(
            "  Relation prepass: {:.1}s ({} matching relations, {} member ways, {} superset ways)",
            start.elapsed().as_secs_f64(),
            matched_relations,
            needed_ways.len(),
            superset_ways_count,
        );
    } else {
        eprintln!(
            "  Relation prepass: {:.1}s (boundary metadata only; membership injected)",
            start.elapsed().as_secs_f64(),
        );
    }
    Ok(RelationPlan {
        needed_ways,
        boundary_way_meta,
        superset_ways_count,
        relations_seen,
    })
}
