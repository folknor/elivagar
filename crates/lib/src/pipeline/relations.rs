use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use crate::emit::{
    EmitCtx, FeatureGeometry, FeatureRecordSink, MultipolygonEmitScratch, PointEmitScratch,
    RecordSink, emit_match,
};
use crate::geometry::poly::frame::cell::RingCapError;
use crate::geometry::tile_geom::GeomView;
use crate::geometry::{
    self,
    multipolygon::{self, MemberRole, MemberWay, RelationPolygon},
};
use crate::shortbread::{self, Hits, Tags};
use crate::sort::{self, FeatureOrder, SortWriter};
use crate::tiling::ZoomRange;
use crate::way_index::{WayId, WayIndexReader};
use pbfhogg::MemberId;

use super::PipelineError;
use super::stats::{FanoutStats, MissingRefStatsAtomic, record_fanout_from_payload_records};

fn member_role(role: &str) -> MemberRole {
    match role {
        "outer" => MemberRole::Outer,
        "inner" => MemberRole::Inner,
        _ => MemberRole::Blank,
    }
}

/// A relation with geometry resolved from way_index, ready for assembly.
/// Its matches were taken in `relation_job` while PBF borrows were alive.
pub(super) struct PreparedRelation {
    pub(super) osm_id: u64,
    /// Matched while the tags are borrowed, finished once the assembled
    /// geometry can be measured.
    pub(super) matches: Hits<'static>,
    pub(super) member_ways: Vec<MemberWay>,
}

/// A matched relation as the block walk leaves it: tags matched and every
/// member role validated while the block is borrowed, member ways named but
/// not yet resolved. Owns no geometry, so a whole block of these is cheap to
/// queue; the way-index reads and coordinate copies happen on the worker
/// that assembles it.
pub(super) struct RelationJob {
    osm_id: u64,
    matches: Hits<'static>,
    /// Way members in member order, duplicates included.
    members: Vec<(MemberRole, WayId)>,
}

/// A relation's tags, all resolved before any matching. Up to 16 pairs stay
/// inline on the stack, so unlike the way path this takes no caller-held
/// scratch; only a relation with more tags allocates, in both the prepass
/// and preparation. The first spill asks for 1 KiB (32 pairs of two `&str`)
/// and copies the 512 inline bytes, then grows by doubling, since
/// `Result` collection gives `SmallVec` no size hint.
///
/// A caller-held scratch was refused on its payoff. The denmark raw alloc
/// cell (7c30e9c9) records 67 B of exclusive allocation per `relation_job`
/// call, so at most about 6.5% of relations spill there. Even if every
/// planet relation (14.1M) spilled, each pass would pay roughly 0.7 to 1.4 s,
/// and at a denmark-like fraction about 0.1 s. In `relation_job` that lands
/// on a saturated tail. In the prepass it can reach wall time only while
/// the planet prepass gates the way phase, which is the prepass's own open
/// question in the performance notes, and that is where the spills are
/// priced if a prepass profile shows them. A block-scoped `Vec` is not a
/// strict win either: it allocates once per block where small relations
/// stay inline today, and keeps an outlier's capacity to block end.
pub(super) fn relation_tags<'a>(
    rel: &pbfhogg::Relation<'a>,
) -> Result<SmallVec<[(&'a str, &'a str); 16]>, PipelineError> {
    rel.tags_checked()
        .collect::<pbfhogg::Result<_>>()
        .map_err(|e| {
            PipelineError::input(format!("invalid tags on PBF relation {}", rel.id())).with_cause(e)
        })
}

/// The block-borrowing half of relation preparation, run on the serial side
/// of the tail's `par_bridge`. Returns None if the relation is not a
/// multipolygon/boundary or has no way members. Invalid tags and member
/// roles fail even for relations that do not match. Tag matching runs here
/// while PBF borrows are alive, so only the matched attribute strings of a
/// queued relation are copied.
///
/// Moving this onto the tail's workers was refused on evidence: the planet
/// tail (103.7 s over 14.1M relations, spilled replay, 32 threads) keeps
/// about 29.5 cores busy throughout, and this job costs about 318 ns per
/// relation (Denmark hotpath), some 4.5 core-seconds at planet hidden under
/// a saturated tail. Reopen only on a profile showing pool workers idle
/// because the bridge is preparing blocks, as opposed to waiting on replay
/// input, spill backpressure or a few expensive relations at the end; a
/// reject-heavy relation input (routes, many roles, few way members) is the
/// shape that could get there. The fix then is decode workers producing
/// bounded batches of jobs that the geometry workers steal one at a time.
#[hotpath::measure]
pub(super) fn relation_job(
    rel: &pbfhogg::Relation<'_>,
    missing_ref_stats: &MissingRefStatsAtomic,
) -> Result<Option<RelationJob>, PipelineError> {
    let tags = relation_tags(rel)?;
    let tag_helper = Tags::new(&tags);
    let bad_role = |error| {
        PipelineError::input(format!("invalid member role on PBF relation {}", rel.id()))
            .with_cause(error)
    };
    // Match while PBF borrows are alive; the matches own their strings only
    // once the relation is known to queue.
    let Some(matches) = shortbread::area_relation_matches(&tag_helper) else {
        for member in rel.members() {
            member.role().map_err(bad_role)?;
        }
        return Ok(None);
    };

    let mut members = Vec::new();
    for member in rel.members() {
        let role = member.role().map_err(bad_role)?;
        match member.id {
            MemberId::Way(way_id) => members.push((member_role(role), WayId::new(way_id))),
            MemberId::Relation(_) => {
                missing_ref_stats.record_relation_non_way_member();
                missing_ref_stats.record_relation_nested_member();
            }
            MemberId::Node(_) => {
                missing_ref_stats.record_relation_non_way_member();
            }
            _ => {
                missing_ref_stats.record_relation_non_way_member();
            }
        }
    }
    if members.is_empty() {
        return Ok(None);
    }
    #[allow(clippy::cast_sign_loss)]
    Ok(Some(RelationJob {
        osm_id: rel.id() as u64,
        matches: matches.into_owned(),
        members,
    }))
}

/// The worker half: resolve a job's member ways through the way index.
/// Missing ways drop out of the member sequence, which otherwise keeps its
/// order. Returns None when no member resolved. `charge` is called with the
/// bytes of every member allocation as it lands, so the caller's in-flight
/// estimate covers a relation still being resolved.
#[hotpath::measure]
fn resolve_relation(
    job: RelationJob,
    way_index: &WayIndexReader,
    missing_ref_stats: &MissingRefStatsAtomic,
    mut charge: impl FnMut(usize),
) -> Result<Option<PreparedRelation>, PipelineError> {
    let mut member_ways: Vec<MemberWay> = Vec::with_capacity(job.members.len());
    charge(
        std::mem::size_of::<PreparedRelation>()
            + job.matches.heap_bytes()
            + member_ways.capacity() * std::mem::size_of::<MemberWay>(),
    );
    let mut had_missing_way_ref = false;
    for (role, way_id) in job.members {
        let way = way_index.get(way_id).map_err(|error| {
            PipelineError::io(
                format!(
                    "failed to read member way {} for relation {}",
                    way_id.as_i64(),
                    job.osm_id
                ),
                error,
            )
        })?;
        if let Some(way) = way {
            charge(way.coords.capacity() * std::mem::size_of::<crate::node_index::LatLonE7>());
            member_ways.push(MemberWay {
                role,
                first_ref: way.first_ref,
                last_ref: way.last_ref,
                coords: way.coords,
            });
        } else {
            had_missing_way_ref = true;
            missing_ref_stats.record_relation_missing_way_ref();
        }
    }
    if had_missing_way_ref {
        missing_ref_stats.record_relation_with_missing_way_refs();
    }
    if member_ways.is_empty() {
        return Ok(None);
    }
    Ok(Some(PreparedRelation {
        osm_id: job.osm_id,
        matches: job.matches,
        member_ways,
    }))
}

/// Shared by the way tasks and the relation tail. Flush at record boundaries
/// so even a single traversal cannot fill past the threshold by more than
/// one record. The coalescer handles chunk sizing.
pub(super) struct SpillRecordSink<'a> {
    sink: RecordSink,
    spill: &'a sort::SpillCoalescer<FeatureOrder>,
    threshold: usize,
}

impl<'a> SpillRecordSink<'a> {
    pub(super) fn new(spill: &'a sort::SpillCoalescer<FeatureOrder>, threshold: usize) -> Self {
        Self {
            sink: RecordSink::new(),
            spill,
            threshold,
        }
    }

    pub(super) fn feature(&mut self) -> FeatureSpillSink<'_, 'a> {
        let start = self.sink.records.len();
        FeatureSpillSink {
            acc: self,
            start,
            spilled_keys: None,
        }
    }

    fn flush(&mut self) {
        self.spill.append(&self.sink.records, &self.sink.payload);
        self.sink.clear_payload();
        // A single unusually large record can still grow the payload arena.
        if self.sink.payload.capacity() > self.threshold.saturating_mul(4) {
            self.sink.payload.shrink_to(self.threshold);
        }
    }

    pub(super) fn finish(mut self) -> sort::RecordTally {
        self.flush();
        self.sink.tally
    }
}

pub(super) struct FeatureSpillSink<'a, 'spill> {
    acc: &'a mut SpillRecordSink<'spill>,
    start: usize,
    // Only needed when the current feature spans a flush. Keep distinct
    // tile/layer keys across batches for exact fanout accounting.
    spilled_keys: Option<FxHashSet<sort::SortKey>>,
}

impl FeatureSpillSink<'_, '_> {
    pub(super) fn record_fanout(self, stats: &mut FanoutStats) {
        let records = &self.acc.sink.records[self.start..];
        let Some(mut keys) = self.spilled_keys else {
            record_fanout_from_payload_records(records, stats);
            return;
        };
        keys.extend(records.iter().map(fanout_key));
        let mut counts = sort::PerLayerZoom::<u32>::default();
        for key in keys {
            if let Some(at) = sort::LayerZoom::of_key(key) {
                counts[at] += 1;
            }
        }
        for layer in shortbread::Layer::ALL {
            for zoom in 0..=crate::tiling::MAX_ZOOM {
                let at = sort::LayerZoom::new(layer, zoom).expect("profile zoom");
                stats.record(at, counts[at]);
            }
        }
    }
}

fn fanout_key(record: &sort::PayloadRef) -> sort::SortKey {
    // Ignore paint rank.
    record.key.tile_layer()
}

impl FeatureRecordSink for FeatureSpillSink<'_, '_> {
    fn push_feature(
        &mut self,
        key: sort::SortKey,
        osm_id: u64,
        geom: GeomView<'_>,
        attrs_buf: &[u8],
    ) {
        self.acc.sink.push_feature(key, osm_id, geom, attrs_buf);
        if self.acc.sink.bytes() >= self.acc.threshold {
            self.spilled_keys
                .get_or_insert_default()
                .extend(self.acc.sink.records[self.start..].iter().map(fanout_key));
            self.acc.flush();
            self.start = 0;
        }
    }
}

/// Per-worker relation emission scratch and record accumulator.
struct RelAcc<'a> {
    sink: SpillRecordSink<'a>,
    point_emit: PointEmitScratch,
    multipolygon_emit: MultipolygonEmitScratch,
    fanout: FanoutStats,
}

impl<'a> RelAcc<'a> {
    fn new(spill: &'a sort::SpillCoalescer<FeatureOrder>, threshold: usize) -> Self {
        Self {
            sink: SpillRecordSink::new(spill, threshold),
            point_emit: PointEmitScratch::new(),
            multipolygon_emit: MultipolygonEmitScratch::new(),
            fanout: FanoutStats::new(),
        }
    }
}

/// One finished fold accumulator's totals, once its records are flushed.
struct RelTotals {
    tally: sort::RecordTally,
    fanout: FanoutStats,
}

impl RelTotals {
    fn new() -> Self {
        Self {
            tally: sort::RecordTally::default(),
            fanout: FanoutStats::new(),
        }
    }
}

/// Totals from the streamed relation tail.
pub(super) struct RelationTail {
    pub(super) rel_count: u64,
    pub(super) features: u64,
    /// Peak of a working-set estimate, not total relation memory: the
    /// prepared-relation struct, match-owned heap capacity and resolved
    /// member and coordinate capacity, charged from `resolve_relation` on.
    /// It excludes each block's queued `RelationJob` vector (bounded by the
    /// block's relation count), the jobs' member-id vectors, and assembly
    /// and emission scratch. A reported counter, never a budget.
    pub(super) max_inflight_bytes: usize,
}

/// Process a stream of relation blocks: prepare + emit, streaming outputs to
/// chunk files. One parallel pass over every relation with a single barrier at
/// the end; per-batch flush barriers previously idled most of the pool on
/// each batch's slowest relation (giant coastal multipolygons: P99 is ~100x
/// P50). `par_bridge` pulls from the block iterator under its internal lock,
/// so only what needs the block borrow runs there: block decode, tag
/// matching and role validation, turning each block into owned
/// `RelationJob`s that name their member ways. Way-index reads, coordinate
/// copies and assembly run on the workers, so neither a huge relation's
/// member lookups nor a page fault in the way index stalls the bridge. The
/// source can be the in-RAM buffer or the frame replay, holding one
/// block's geometry-free jobs plus each worker's one relation's geometry.
#[hotpath::measure]
// too_many_lines is visible only without the hotpath feature, whose measure
// macro re-wraps the body.
// Panics: a poisoned lock is unrecoverable; the Result carries
// relation-source and preparation errors. Chunk write failures are held by
// the spill coalescer and reported at its finish.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::unwrap_in_result
)]
pub(super) fn process_relation_blocks(
    relation_blocks: impl Iterator<Item = Result<pbfhogg::PrimitiveBlock, PipelineError>> + Send,
    way_index: &WayIndexReader,
    missing_ref_stats: &MissingRefStatsAtomic,
    window: ZoomRange,
    sort_writer: &mut SortWriter<FeatureOrder>,
    spill: &sort::SpillCoalescer<FeatureOrder>,
    fanout_stats: &mut FanoutStats,
    fanout_caps: &[Option<std::num::NonZeroU32>; shortbread::Layer::count()],
    polygon_simplify_factor: f64,
) -> Result<RelationTail, PipelineError> {
    use rayon::prelude::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    // Per-worker sink flush threshold. The accumulators live for the WHOLE
    // tail, so a large threshold multiplies across workers - measured as a
    // 5.2 -> 12.1 GB peak-RSS regression on norway when the streamed tail
    // first flushed at the full sort budget. A flush is now a memcpy into
    // the shared coalescer (which handles chunk sizing), so small is cheap.
    const REL_ACC_FLUSH_BYTES: usize = 8 * 1024 * 1024;
    let flush_threshold = sort_writer.chunk_size_bytes().min(REL_ACC_FLUSH_BYTES);

    let rel_count = AtomicU64::new(0);
    let inflight_bytes = AtomicUsize::new(0);
    let max_inflight_bytes = AtomicUsize::new(0);
    let preparation_error = std::sync::Mutex::new(None::<PipelineError>);

    let result = relation_blocks
        .flat_map(|block| {
            let block = match block {
                Ok(block) => block,
                Err(error) => {
                    let mut slot = preparation_error
                        .lock()
                        .expect("relation preparation error lock");
                    if slot.is_none() {
                        *slot = Some(error);
                    }
                    return Vec::new().into_iter();
                }
            };
            // Jobs own their data, so the block drops as soon as its
            // relations are walked. They carry no geometry, so a block's
            // worth of them is small.
            let jobs: Vec<RelationJob> = block
                .elements()
                .filter_map(|element| {
                    let pbfhogg::Element::Relation(rel) = element else {
                        return None;
                    };
                    rel_count.fetch_add(1, Ordering::Relaxed);
                    match relation_job(&rel, missing_ref_stats) {
                        Ok(job) => job,
                        Err(error) => {
                            let mut slot = preparation_error
                                .lock()
                                .expect("relation preparation error lock");
                            if slot.is_none() {
                                *slot = Some(error);
                            }
                            None
                        }
                    }
                })
                .collect();
            jobs.into_iter()
        })
        .par_bridge()
        .fold(
            || RelAcc::new(spill, flush_threshold),
            |mut acc, job| {
                // Live resolved geometry, charged as each member lands and
                // released once the relation is done or has failed.
                let mut rel_bytes = 0usize;
                let resolved = resolve_relation(job, way_index, missing_ref_stats, |bytes| {
                    rel_bytes += bytes;
                    let now = inflight_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
                    max_inflight_bytes.fetch_max(now, Ordering::Relaxed);
                });
                let rel = match resolved {
                    Ok(Some(rel)) => rel,
                    Ok(None) => {
                        inflight_bytes.fetch_sub(rel_bytes, Ordering::Relaxed);
                        return acc;
                    }
                    Err(error) => {
                        let mut slot = preparation_error
                            .lock()
                            .expect("relation preparation error lock");
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        inflight_bytes.fetch_sub(rel_bytes, Ordering::Relaxed);
                        return acc;
                    }
                };
                let mut records = acc.sink.feature();
                if let Err(error) = process_prepared_relation_into(
                    rel,
                    window,
                    &mut records,
                    &mut acc.point_emit,
                    &mut acc.multipolygon_emit,
                    fanout_caps,
                    polygon_simplify_factor,
                    &mut acc.fanout,
                ) {
                    // The tail runs to its barrier and returns the first
                    // failure from preparation or emission.
                    let mut slot = preparation_error
                        .lock()
                        .expect("relation preparation error lock");
                    if slot.is_none() {
                        *slot = Some(error.into());
                    }
                }
                records.record_fanout(&mut acc.fanout);
                // Drop the geometry-scaled scratches after EVERY relation.
                // The fold accumulator lives for the whole tail (par_bridge
                // keeps one per worker), so warm scratch ratchets to the
                // fattest relation a worker ever processed - measured at NA
                // scale as ~18 GB of phase12 anon across the pool (24 workers
                // x ~750 MB), evicting the page cache the tail's own way_index
                // mmap reads depend on (2M major faults). Gated variants were
                // tried and refuted: a 1 MiB prepared-bytes gate left 14 GB
                // and adding a 2 MiB emitted-bytes gate left 12.6 GB, because
                // many sub-gate relations contribute to the retained scratch.
                // The unconditional drop measured 5.95 GB peak phase12 anon
                // at an identical NA wall (288s). Engine-internal reuse
                // (e2284ec) still happens within a single operation.
                acc.multipolygon_emit = MultipolygonEmitScratch::new();
                inflight_bytes.fetch_sub(rel_bytes, Ordering::Relaxed);
                acc
            },
        )
        // Finalize each fold accumulator on its worker the moment its batch
        // completes: flush the residual records to the coalescer and drop the
        // scratches. A finished accumulator queues for its reduce sibling
        // holding whatever capacity it ratcheted, and par_bridge produces
        // hundreds of batch accumulators - measured at NA as ~13 GB of
        // phase12 anon AFTER the per-relation monster gates landed. Every
        // record has left through the coalescer by here, so what reduces is
        // the record tally and fanout totals.
        .map(|acc| RelTotals {
            tally: acc.sink.finish(),
            fanout: acc.fanout,
        })
        .reduce(RelTotals::new, |mut a, b| {
            a.tally.merge(&b.tally);
            a.fanout.merge(&b.fanout);
            a
        });

    if let Some(error) = preparation_error
        .into_inner()
        .expect("relation preparation error lock poisoned")
    {
        return Err(error);
    }

    fanout_stats.merge(&result.fanout);
    sort_writer.merge_tally(&result.tally);
    Ok(RelationTail {
        rel_count: rel_count.into_inner(),
        features: result.tally.total_records,
        max_inflight_bytes: max_inflight_bytes.into_inner(),
    })
}

/// Process a prepared relation's geometry into an external buffer (CPU-bound).
/// Called from rayon worker threads via `RelAcc` fold. Reuses the caller's
/// sink and emission scratch to avoid per-relation allocation.
#[hotpath::measure]
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
pub(super) fn process_prepared_relation_into(
    rel: PreparedRelation,
    window: ZoomRange,
    sink: &mut impl FeatureRecordSink,
    point_emit: &mut PointEmitScratch,
    multipolygon_emit: &mut MultipolygonEmitScratch,
    fanout_caps: &[Option<std::num::NonZeroU32>; shortbread::Layer::count()],
    polygon_simplify_factor: f64,
    fanout: &mut FanoutStats,
) -> Result<(), RingCapError> {
    // Pins keep shared vertices through polygon simplification; a relation
    // feeding only label layers places points and never reads them.
    let pins = if rel.matches.fills_polygon() {
        multipolygon::Pins::Build
    } else {
        multipolygon::Pins::Skip
    };
    let components =
        multipolygon::assemble(&rel.member_ways, &mut multipolygon_emit.assembly, pins);
    if components.is_empty() {
        return Ok(());
    }
    // Dequantized once, and only if an area rule or a label needs it.
    let label_polygons = std::cell::OnceCell::<Vec<RelationPolygon>>::new();
    let dequantized =
        || label_polygons.get_or_init(|| components.iter().map(RelationPolygon::from).collect());
    let matches = rel.matches.finish(|| {
        dequantized()
            .iter()
            .map(|polygon| {
                geometry::polygon::area_sq_meters(&polygon.outer)
                    - polygon
                        .holes
                        .iter()
                        .map(|inner| geometry::polygon::area_sq_meters(inner))
                        .sum::<f64>()
            })
            .sum()
    });

    let ctx = EmitCtx {
        window,
        fanout_caps,
        polygon_simplify_factor,
    };
    for m in &matches {
        if let Some(strategy) = m.layer.polygon_point_strategy() {
            if let Some(label_point) = multipolygon::relation_label_point(dequantized(), strategy) {
                emit_match(
                    rel.osm_id,
                    FeatureGeometry::AreaLabel {
                        point: &label_point,
                    },
                    m,
                    &ctx,
                    sink,
                    point_emit,
                )?;
            }
            continue;
        }
        debug_assert!(
            m.geom_expect != shortbread::GeomExpect::Polygon || pins == multipolygon::Pins::Build,
            "a polygon fill emitted from a relation assembled without pins"
        );
        emit_match(
            rel.osm_id,
            FeatureGeometry::Area {
                components: &components,
                polygon: multipolygon_emit,
                fanout,
            },
            m,
            &ctx,
            sink,
            point_emit,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod source_error_tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn relation_rejects_an_out_of_range_member_role() {
        // Relation 7 is a forest multipolygon with one way member. Index 5
        // is just past the string table, whose entries run from 0 to 4.
        let block = pbfhogg::PrimitiveBlock::from_vec(
            b"\x0a\x27\x0a\x00\x0a\x04type\x0a\x0cmultipolygon\x0a\x07landuse\x0a\x06forest\
              \x12\x15\x22\x13\x08\x07\x12\x02\x01\x03\x1a\x02\x02\x04\
              \x42\x01\x05\x4a\x01\x02\x52\x01\x01"
                .to_vec(),
        )
        .expect("valid relation block structure");
        let Some(pbfhogg::Element::Relation(rel)) = block.elements().next() else {
            panic!("expected a relation");
        };
        let Err(error) = relation_job(&rel, &MissingRefStatsAtomic::default()) else {
            panic!("malformed role must fail the relation");
        };
        assert_eq!(error.kind(), crate::ErrorKind::InputRefused);
        assert!(
            error
                .to_string()
                .contains("invalid member role on PBF relation 7")
        );
        let cause = error
            .source()
            .and_then(|cause| cause.downcast_ref::<pbfhogg::Error>())
            .expect("original role error");
        assert!(matches!(
            cause.kind(),
            pbfhogg::ErrorKind::StringtableIndexOutOfBounds { index: 5 }
        ));
    }

    #[test]
    fn relation_source_failure_retains_class_and_cause() {
        let dir = tempfile::Builder::new()
            .prefix("relation-source-error-")
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .expect("project-local test directory");
        let way_index = crate::way_index::WayIndexWriter::create(dir.path())
            .expect("way writer")
            .finish_writing()
            .expect("empty way reader");
        let mut writer = SortWriter::<FeatureOrder>::new(
            &dir.path().join("sort"),
            1024,
            sort::ChunkCompression::None,
        )
        .expect("sort writer");
        let spill = sort::SpillCoalescer::<FeatureOrder>::new(writer.chunk_sink(), 1024);
        let source_error = PipelineError::failed("PBF read failed")
            .with_cause(std::io::Error::from_raw_os_error(5));
        let result = process_relation_blocks(
            std::iter::once(Err(source_error)),
            &way_index,
            &MissingRefStatsAtomic::default(),
            ZoomRange::new(0, 14).expect("zoom window"),
            &mut writer,
            &spill,
            &mut FanoutStats::new(),
            &[None; shortbread::Layer::count()],
            1.0,
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("source failure must abort the relation tail"),
        };
        assert_eq!(error.kind(), crate::ErrorKind::Failed);
        assert_eq!(
            error
                .source()
                .expect("PBF source")
                .downcast_ref::<std::io::Error>()
                .expect("original I/O cause")
                .raw_os_error(),
            Some(5)
        );
    }
}

#[cfg(test)]
mod spill_tests {
    use super::*;
    use crate::shortbread::Layer;
    use crate::tiling::TileId;

    #[test]
    fn a_feature_can_flush_midway_without_splitting_its_fanout() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("test directory");
        let writer = SortWriter::<FeatureOrder>::new(dir.path(), 1, sort::ChunkCompression::None)
            .expect("sort writer");
        let spill = sort::SpillCoalescer::<FeatureOrder>::new(writer.chunk_sink(), 1);
        let prior_key = sort::SortKey::new(TileId::at(1, 0, 0), Layer::Streets, 0);
        let tile = TileId::at(1, 1, 0);
        let key = sort::SortKey::new(tile, Layer::Streets, 0);
        let ranked_key = sort::SortKey::new(tile, Layer::Streets, 1);
        let mut geom = crate::geometry::tile_geom::TileGeomBuf::default();
        geom.point((0, 0));
        let mut sample = RecordSink::new();
        sample.push_feature(prior_key, 7, geom.view(), &[0]);
        let mut acc = SpillRecordSink::new(&spill, 2 * sample.bytes());
        let mut fanout = FanoutStats::new();

        let mut prior = acc.feature();
        prior.push_feature(prior_key, 7, geom.view(), &[0]);
        prior.record_fanout(&mut fanout);
        assert_eq!(writer.chunk_count(), 0);

        let mut records = acc.feature();
        records.push_feature(key, 8, geom.view(), &[0]);
        assert_eq!(
            writer.chunk_count(),
            1,
            "flush must occur before the feature ends"
        );
        records.push_feature(ranked_key, 8, geom.view(), &[0]);
        records.record_fanout(&mut fanout);
        let at = sort::LayerZoom::new(Layer::Streets, 1).expect("streets zoom");
        assert_eq!(fanout.feature_count[at], 2);
        assert_eq!(fanout.sum_tiles[at], 2);
        assert_eq!(fanout.max_tiles[at], 1);

        assert_eq!(acc.finish().total_records, 3);
        assert_eq!(spill.finish().expect("spill paths").len(), 2);
    }
}

#[cfg(test)]
mod tests;
