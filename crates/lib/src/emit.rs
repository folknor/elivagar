//! Convert matched OSM features into sort records.

use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use std::num::NonZeroU32;
use std::sync::atomic::Ordering;

use crate::debug::RING_CAP;
use crate::geometry::poly::Shape;
use crate::geometry::poly::pyramid::{
    PyramidParams, PyramidScratch, PyramidStats, PyramidZooms, RingCapError, Simplifier,
    emit_shape_pyramid,
};
use crate::geometry::poly::ring::PinnedRings;
use crate::geometry::poly::space::{
    IntRect, PyramidCell, TILE_BUFFER_I32, quantize_polygon_into, quantize_polygon_pinned_into,
    shape_bbox, tile_cover,
};
use crate::geometry::polygon::{Area, ExtentUnits, MIN_POLY_AREA_AREA, RENDER_PX};
use crate::geometry::{
    self,
    clip::{self, ClipRect},
    projection::{MercBbox, Point},
    simplify::least_rotation,
    tiles::{BUFFER_FRACTION, merc_bbox},
};
use crate::multipolygon::MemberWay;
use crate::mvt::{self, GeomType};
use crate::pipeline::stats::{CapEvent, FanoutStats};
use crate::shortbread::{GeomExpect, Layer, LayerMatch, OsmGeomType, PolygonPointStrategy};
use crate::sort::{self, LayerZoom, RecordTally, SortRecord};
use crate::tiling::{MAX_ZOOM, TileId, ZOOM_COUNT, ZoomRange};
use crate::wire_format::{
    append_feature_data_with_attrs, encode_attrs_bytes, encode_feature_data_with_attrs,
};
use rustc_hash::FxHashMap;

// ---------------------------------------------------------------------------
// Antimeridian helpers (shared by phase12 and relations)
// ---------------------------------------------------------------------------

#[inline]
fn wrap_unit_x(x: f64) -> f64 {
    x.rem_euclid(1.0)
}

fn has_antimeridian_jump(points: &[Point]) -> bool {
    points
        .windows(2)
        .any(|edge| (edge[1].x - edge[0].x).abs() > 0.5)
}

pub(crate) fn unwrap_antimeridian_path(points: &mut [Point], closed: bool) -> bool {
    if points.len() < 2 {
        return false;
    }
    if closed {
        let last = points.len() - 1;
        let crosses = has_antimeridian_jump(points);
        if crosses {
            unwrap_antimeridian_cycle(&mut points[..last]);
        }
        points[last] = points[0];
        return crosses;
    }
    let mut changed = false;
    for i in 1..points.len() {
        let prev = points[i - 1].x;
        let mut x = points[i].x;
        while x - prev > 0.5 {
            x -= 1.0;
            changed = true;
        }
        while prev - x > 0.5 {
            x += 1.0;
            changed = true;
        }
        points[i].x = x;
    }
    changed
}

fn unwrap_antimeridian_cycle(cycle: &mut [Point]) {
    let start = least_rotation(cycle, &[]);
    // Visit the wrapped cycle from its canonical start without moving the
    // vertices: pin masks and the raw line start refer to source indices.
    // A world-winding cycle cannot close with all its short edges. Put
    // the discontinuity on the edge entering the canonical start.
    let (before_start, from_start) = cycle.split_at_mut(start);
    let mut prev_x = from_start[0].x;
    let mut offset = 0.0;
    for point in from_start[1..].iter_mut().chain(before_start) {
        let x = point.x;
        let dx = x - prev_x;
        // A half-world edge has two equally short lifts. Keep the signed
        // wrapped delta so the choice does not depend on the world's offset.
        if dx > 0.5 {
            offset -= 1.0;
        } else if dx < -0.5 {
            offset += 1.0;
        }
        point.x = x + offset;
        prev_x = x;
    }
}

fn antimeridian_shifts_for_bbox(bbox: &MercBbox) -> SmallVec<[f64; 3]> {
    let mut shifts = SmallVec::new();
    shifts.push(0.0);
    if bbox.min_x < 0.0 {
        shifts.push(1.0);
    }
    if bbox.max_x > 1.0 {
        shifts.push(-1.0);
    }
    shifts
}

fn canonical_seam_line(
    points: &[Point],
    pins: &[bool],
    bbox: &MercBbox,
) -> Option<(Vec<Point>, Vec<bool>)> {
    let (last, cycle) = points.split_last()?;
    let first = cycle.first()?;
    if cycle.len() < 3
        || first.x.to_bits() != last.x.to_bits()
        || first.y.to_bits() != last.y.to_bits()
    {
        return None;
    }
    // A winding ring can keep all its vertices in the base world and
    // cross the seam only at its closing discontinuity.
    if bbox.min_x >= 0.0
        && bbox.max_x <= 1.0
        && (bbox.max_x - bbox.min_x <= 0.5 || !has_antimeridian_jump(points))
    {
        return None;
    }

    // Clipping a loop from its source start can split a visible segment
    // there. Canonicalize the sequence and move the pins with it.
    let mut rotated_pins: Vec<bool> = (0..cycle.len())
        .map(|i| pins.get(i).copied().unwrap_or(false))
        .collect();
    rotated_pins[0] |= pins.get(cycle.len()).copied().unwrap_or(false);
    let start = least_rotation(cycle, &rotated_pins);
    let rotated = cycle[start..]
        .iter()
        .chain(&cycle[..start])
        .copied()
        .chain(std::iter::once(cycle[start]))
        .collect();
    rotated_pins.rotate_left(start);
    rotated_pins.push(rotated_pins[0]);
    Some((rotated, rotated_pins))
}

// ---------------------------------------------------------------------------
// Shared vertex helpers (used by both phase12 and relations)
// ---------------------------------------------------------------------------

#[inline]
fn merc_point_key(p: &Point) -> (i64, i64) {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let x = (p.x * 1_000_000_000_000.0).round() as i64;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let y = (p.y * 1_000_000_000_000.0).round() as i64;
    (x, y)
}

pub(crate) fn relation_shared_vertex_keys(member_ways: &[MemberWay]) -> FxHashSet<(i64, i64)> {
    let mut counts: FxHashMap<(i64, i64), u8> = FxHashMap::default();
    let mut local: FxHashSet<(i64, i64)> = FxHashSet::default();
    for mw in member_ways {
        local.clear();
        if mw.coords.len() < 2 {
            continue;
        }
        let is_closed = mw.coords.len() >= 4
            && merc_point_key(&mw.coords[0]) == merc_point_key(&mw.coords[mw.coords.len() - 1]);
        let end = if is_closed {
            mw.coords.len().saturating_sub(1)
        } else {
            mw.coords.len()
        };
        for p in &mw.coords[..end] {
            local.insert(merc_point_key(p));
        }
        for key in &local {
            counts
                .entry(*key)
                .and_modify(|c| *c = c.saturating_add(1))
                .or_insert(1);
        }
    }
    counts
        .into_iter()
        .filter_map(|(k, c)| (c >= 2).then_some(k))
        .collect()
}

fn relation_vertex_is_pinned(keys: &FxHashSet<(i64, i64)>, point: &Point) -> bool {
    let key = merc_point_key(point);
    // Ring unwrapping and seam emission can translate the geometry by whole
    // worlds. The source member keys still use the original wrapped copy.
    let wrapped_x = key.0.rem_euclid(1_000_000_000_000);
    keys.contains(&key)
        || keys.contains(&(wrapped_x, key.1))
        || (wrapped_x == 0 && keys.contains(&(1_000_000_000_000, key.1)))
}

// ---------------------------------------------------------------------------
// Scratch types for geometry emission
// ---------------------------------------------------------------------------

pub(crate) struct PointEmitScratch {
    geom_buf: Vec<u32>,
    attrs_buf: Vec<u8>,
}

impl PointEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            geom_buf: Vec::new(),
            attrs_buf: Vec::new(),
        }
    }
}

pub(crate) struct LineEmitScratch {
    geom_buf: Vec<u32>,
    attrs_buf: Vec<u8>,
    tc_buf: Vec<(i32, i32)>,
    simplify_keep: Vec<bool>,
    simplify_buf: Vec<Point>,
    pinned_idxs: Vec<usize>,
}

impl LineEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            geom_buf: Vec::new(),
            attrs_buf: Vec::new(),
            tc_buf: Vec::new(),
            simplify_keep: Vec::new(),
            simplify_buf: Vec::new(),
            pinned_idxs: Vec::new(),
        }
    }
}

pub(crate) struct PolygonEmitScratch {
    pyramid: PyramidScratch,
    attrs_by_zoom: [Option<Vec<u8>>; ZOOM_COUNT],
    pin_keys: FxHashSet<(i64, i64)>,
    base_pins: FxHashSet<(i32, i32)>,
    cap_events: Vec<CapEvent>,
    /// Quantized base shape + pin flags, ring Vecs recycled across features
    /// (H6: one fresh Shape per feature was 5.2 GB per denmark build).
    shape_base: Shape,
    flags_base: PinnedRings,
}

impl PolygonEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            pyramid: PyramidScratch::new(),
            attrs_by_zoom: std::array::from_fn(|_| None),
            pin_keys: FxHashSet::default(),
            base_pins: FxHashSet::default(),
            cap_events: Vec::new(),
            shape_base: Shape::new(),
            flags_base: PinnedRings::default(),
        }
    }
}

pub(crate) struct MultipolygonEmitScratch {
    pyramid: PyramidScratch,
    attrs_by_zoom: [Option<Vec<u8>>; ZOOM_COUNT],
    base_pins: FxHashSet<(i32, i32)>,
    cap_events: Vec<CapEvent>,
    /// See `PolygonEmitScratch::shape_base`.
    shape_base: Shape,
    flags_base: PinnedRings,
}

impl MultipolygonEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            pyramid: PyramidScratch::new(),
            attrs_by_zoom: std::array::from_fn(|_| None),
            base_pins: FxHashSet::default(),
            cap_events: Vec::new(),
            shape_base: Shape::new(),
            flags_base: PinnedRings::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Sort record push helper
// ---------------------------------------------------------------------------

pub(crate) struct RecordSink {
    pub(crate) records: Vec<sort::PayloadRef>,
    pub(crate) payload: Vec<u8>,
    pub(crate) tally: RecordTally,
}

impl RecordSink {
    pub(crate) fn new() -> Self {
        Self {
            records: Vec::new(),
            payload: Vec::new(),
            tally: RecordTally::new(),
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        self.payload.len() + self.records.len() * std::mem::size_of::<sort::PayloadRef>()
    }

    pub(crate) fn clear_payload(&mut self) {
        self.records.clear();
        self.payload.clear();
    }
}

impl Default for RecordSink {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) trait FeatureRecordSink {
    fn push_feature(
        &mut self,
        key: sort::SortKey,
        osm_id: u64,
        geom_type: GeomType,
        geom_buf: &[u32],
        attrs_buf: &[u8],
    );
}

#[derive(Clone, Copy)]
struct FeatureId(u64);

#[derive(Clone, Copy)]
enum FeatureSource {
    Node,
    Way,
    Relation,
}

impl FeatureId {
    // Leave room for every type code below JavaScript's Number.MAX_SAFE_INTEGER.
    const MAX_OSM_ID: u64 = ((1_u64 << 53) - 1 - 3) / 10;

    fn for_osm_feature(layer: Layer, source: FeatureSource, osm_id: u64) -> Self {
        // Node, way, and relation ids reach this dispatch as their raw numeric
        // IDs, so mixed-source layers need an explicit type tag.
        let source_types = [
            layer.accepts(OsmGeomType::Node),
            layer.accepts(OsmGeomType::OpenWay) || layer.accepts(OsmGeomType::ClosedWay),
            layer.accepts(OsmGeomType::MultiPolygon),
        ];
        if source_types
            .into_iter()
            .filter(|accepted| *accepted)
            .count()
            < 2
        {
            return Self(osm_id);
        }

        // Match Planetiler's decimal type codes while keeping ids exact in
        // MapLibre's JavaScript Number feature-state keys. Ocean features are
        // emitted separately and keep their existing ids.
        assert!(
            osm_id <= Self::MAX_OSM_ID,
            "OSM id {osm_id} exceeds the JavaScript-safe namespaced feature id limit {}",
            Self::MAX_OSM_ID,
        );
        let type_code: u64 = match source {
            FeatureSource::Node => 1,
            FeatureSource::Way => 2,
            FeatureSource::Relation => 3,
        };
        Self(osm_id * 10 + type_code)
    }
}

/// The feature helpers keep the raw OSM id for diagnostics. This sink assigns
/// the layer-scoped, source-typed id when the feature enters the sort stream.
struct NamespacedFeatureSink<'a, T> {
    inner: &'a mut T,
    feature_id: FeatureId,
}

impl<T: FeatureRecordSink> FeatureRecordSink for NamespacedFeatureSink<'_, T> {
    fn push_feature(
        &mut self,
        key: sort::SortKey,
        _osm_id: u64,
        geom_type: GeomType,
        geom_buf: &[u32],
        attrs_buf: &[u8],
    ) {
        self.inner
            .push_feature(key, self.feature_id.0, geom_type, geom_buf, attrs_buf);
    }
}

impl FeatureRecordSink for Vec<SortRecord> {
    fn push_feature(
        &mut self,
        key: sort::SortKey,
        osm_id: u64,
        geom_type: GeomType,
        geom_buf: &[u32],
        attrs_buf: &[u8],
    ) {
        let data = encode_feature_data_with_attrs(osm_id, geom_type, geom_buf, attrs_buf);
        self.push(SortRecord { key, data });
    }
}

impl FeatureRecordSink for RecordSink {
    fn push_feature(
        &mut self,
        key: sort::SortKey,
        osm_id: u64,
        geom_type: GeomType,
        geom_buf: &[u32],
        attrs_buf: &[u8],
    ) {
        let range = append_feature_data_with_attrs(
            &mut self.payload,
            osm_id,
            geom_type,
            geom_buf,
            attrs_buf,
        );
        let len = range.end - range.start;
        self.records.push(sort::PayloadRef {
            key,
            offset: range.start,
            len,
        });
        self.tally.record(key, len);
    }
}

/// Push a single encoded feature into the sort record buffer.
/// Shared by all geometry emitters (point, line, polygon, multipolygon).
#[inline]
#[allow(clippy::too_many_arguments)]
fn push_sort_record<T: FeatureRecordSink + ?Sized>(
    tile_id: TileId,
    osm_id: u64,
    layer: Layer,
    paint_rank: u8,
    geom_type: GeomType,
    geom_buf: &[u32],
    attrs_buf: &[u8],
    records: &mut T,
) {
    let key = sort::SortKey::new(tile_id, layer, paint_rank);
    records.push_feature(key, osm_id, geom_type, geom_buf, attrs_buf);
}

/// OSM polygons quantize on the profile's top-zoom grid whatever the run's
/// zoom window, so a narrowed archive's polygons match a full build's.
const OSM_POLYGON_MAX_Z: u8 = MAX_ZOOM;

fn polygon_min_area(z: u8, layer: Layer) -> Area {
    if z >= OSM_POLYGON_MAX_Z || layer == Layer::StreetPolygons || layer == Layer::Bridges {
        Area::ZERO
    } else {
        MIN_POLY_AREA_AREA
    }
}

const OSM_DP_TOL_PX: i64 = RENDER_PX.get();

fn polygon_dp_tol(z: u8, tol_scale: f64) -> ExtentUnits {
    if z >= OSM_POLYGON_MAX_Z {
        ExtentUnits::new(0)
    } else {
        #[allow(clippy::cast_possible_truncation)]
        let tol = (OSM_DP_TOL_PX as f64 * tol_scale).round() as i64;
        ExtentUnits::new(tol.max(0))
    }
}

fn fill_pin_keys_from_mask(
    points: &[Point],
    preserve_vertex_mask: &[bool],
    out: &mut FxHashSet<(i64, i64)>,
) {
    out.clear();
    for (p, &keep) in points.iter().zip(preserve_vertex_mask) {
        if keep {
            out.insert(merc_point_key(p));
        }
    }
}

fn fill_base_pins(shape: &Shape, flags: &PinnedRings, out: &mut FxHashSet<(i32, i32)>) {
    out.clear();
    out.extend(flags.pinned_points_for(shape).map(|p| (p.x, p.y)));
}

fn polygon_z_start(merc: &[Point], z_lo: u8, z_hi: u8) -> Option<u8> {
    (z_lo..=z_hi)
        .find(|&z| z == OSM_POLYGON_MAX_Z || !geometry::simplify::merc_bbox_is_subpixel(merc, z))
}

fn tile_count_for_base_rect(rect: IntRect, maxz: u8, z: u8) -> u64 {
    let (tx_min, tx_max, ty_min, ty_max) = tile_cover(rect, maxz, z, TILE_BUFFER_I32);
    u64::from(tx_max - tx_min + 1) * u64::from(ty_max - ty_min + 1)
}

fn polygon_z_bottom_after_caps(
    shape_base: &Shape,
    z_start: u8,
    z_hi: u8,
    layer: Layer,
    osm_id: u64,
    fanout_cap: Option<NonZeroU32>,
    cap_events: &mut Vec<CapEvent>,
) -> Option<u8> {
    let Some(fanout_cap) = fanout_cap else {
        return Some(z_hi);
    };
    let bbox = shape_bbox(shape_base)?;
    let mut z_bottom = z_hi;
    let event = |z: u8, bbox_tiles: u64| CapEvent {
        at: LayerZoom::new(layer, z).expect("OSM polygon zooms are profile zooms"),
        bbox_tiles,
        osm_id,
    };
    for z in z_start..=z_hi {
        let bbox_tiles = tile_count_for_base_rect(bbox, OSM_POLYGON_MAX_Z, z);
        if bbox_tiles > u64::from(fanout_cap.get()) {
            cap_events.push(event(z, bbox_tiles));
            if z == z_start {
                return None;
            }
            z_bottom = z - 1;
            for capped_z in z + 1..=z_hi {
                let capped_tiles = tile_count_for_base_rect(bbox, OSM_POLYGON_MAX_Z, capped_z);
                cap_events.push(event(capped_z, capped_tiles));
            }
            break;
        }
    }
    Some(z_bottom)
}

/// The zoom plan of one OSM polygon under a run's zoom window `z_lo..=z_hi`.
///
/// Construction is canonical: the first zoom comes from the layer's own range
/// (`m.min_zoom..=MAX_ZOOM`), not the window, because the pyramid clips
/// every zoom from its root fragments and a root chosen inside a raised window
/// would reach that zoom along a different path than a full build does. Only
/// the descent's floor is cut at the window's top, which cannot change a
/// shallower zoom, and the sink drops zooms below the window. Returns
/// `(z_top, z_bottom)` for the pyramid, or `None` when the polygon has no tile
/// in the window. Cap events describe the requested archive: only zooms in
/// the window are kept.
#[allow(clippy::too_many_arguments)]
fn polygon_zoom_plan(
    shape_base: &Shape,
    merc: &[Point],
    m: &LayerMatch,
    z_lo: u8,
    z_hi: u8,
    osm_id: u64,
    fanout_cap: Option<NonZeroU32>,
    cap_events: &mut Vec<CapEvent>,
) -> Option<(u8, u8)> {
    // `z_lo..=z_hi` is the layer range already intersected with the window
    // (`emit_match`), so the layer's own bounds contain it.
    let z_start = polygon_z_start(merc, m.min_zoom, MAX_ZOOM)?;
    if z_start > z_hi {
        return None;
    }
    let z_bottom = polygon_z_bottom_after_caps(
        shape_base, z_start, z_hi, m.layer, osm_id, fanout_cap, cap_events,
    );
    cap_events.retain(|event| event.at.zoom() >= z_lo);
    let z_bottom = z_bottom?;
    (z_bottom >= z_lo).then_some((z_start, z_bottom))
}

fn clear_attrs_cache(cache: &mut [Option<Vec<u8>>; ZOOM_COUNT]) {
    cache.fill_with(|| None);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Per-invocation emission policy. Layer indices must have a configured cap slot.
pub(crate) struct EmitCtx<'a> {
    /// The run's zoom window: only zooms inside it are emitted.
    pub(crate) window: ZoomRange,
    pub(crate) fanout_caps: &'a [Option<NonZeroU32>],
    pub(crate) polygon_simplify_factor: f64,
}

pub(crate) enum FeatureGeometry<'a> {
    Node(&'a Point),
    Way {
        coords: &'a [Point],
        pins: &'a [bool],
        /// Raw input keeps a closed line's source start because block-local
        /// pins can miss a junction there. Raw input trades exact cross-block
        /// junction pinning for lower RSS and serial wall time by skipping
        /// the global prepass. This keeps raw simplification start-dependent.
        /// With pbfhogg's injected global pins, closed-line simplification is
        /// start-independent. Polygons ignore this flag.
        line_start_required: bool,
        line: &'a mut LineEmitScratch,
        polygon: &'a mut PolygonEmitScratch,
        fanout: &'a mut FanoutStats,
    },
    Area {
        outer: &'a [Point],
        inners: &'a [Vec<Point>],
        pins: &'a FxHashSet<(i64, i64)>,
        polygon: &'a mut MultipolygonEmitScratch,
        fanout: &'a mut FanoutStats,
    },
    AreaLabel {
        point: &'a Point,
    },
}

fn harvest_cap_events(events: &mut Vec<CapEvent>, fanout: &mut FanoutStats) {
    for event in events.drain(..) {
        fanout.record_cap(event);
    }
}

/// The only LayerMatch dispatch. Harvest after each polygon call, before the
/// next shifted copy or component can clear the emitter's event buffer.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn emit_match(
    osm_id: u64,
    geometry: FeatureGeometry<'_>,
    m: &LayerMatch,
    ctx: &EmitCtx<'_>,
    records: &mut impl FeatureRecordSink,
    point: &mut PointEmitScratch,
) -> Result<u64, RingCapError> {
    // A layer range that is empty (an area rule may raise `min_zoom` past
    // the top) or misses the window emits nothing.
    let Some(zooms) = ZoomRange::new(m.min_zoom, MAX_ZOOM).and_then(|r| r.intersect(ctx.window))
    else {
        return Ok(0);
    };
    let (z_lo, z_hi) = (zooms.first(), zooms.last());
    let source = match &geometry {
        FeatureGeometry::Node(_) => FeatureSource::Node,
        FeatureGeometry::Way { .. } => FeatureSource::Way,
        FeatureGeometry::Area { .. } | FeatureGeometry::AreaLabel { .. } => FeatureSource::Relation,
    };
    let feature_id = FeatureId::for_osm_feature(m.layer, source, osm_id);
    let mut records = NamespacedFeatureSink {
        inner: records,
        feature_id,
    };
    match m.geom_expect {
        // Keep one tile per point per zoom. Shortbread leaves point buffering
        // to the producer, and Shortbread Tilemaker indexes nodes in their
        // containing tile.
        GeomExpect::Point | GeomExpect::PolygonCentroid | GeomExpect::PolygonPointOnSurface => {
            Ok(match geometry {
                FeatureGeometry::Node(p) => {
                    // Preserve the node's projected world-edge coordinate;
                    // centroid wrapping applies only to way/area geometry.
                    let bbox = merc_bbox(std::slice::from_ref(p));
                    let mut count = 0;
                    for z in z_lo..=z_hi {
                        encode_attrs_bytes(&mut point.attrs_buf, &m.attrs, z);
                        geometry::tiles::for_each_tile_in_bbox(&bbox, z, |tx, ty| {
                            let (px, py) = geometry::projection::merc_to_tile_px(p, tx, ty, z);
                            mvt::encode_point(&mut point.geom_buf, px, py);
                            push_sort_record(
                                TileId::at(z, tx, ty),
                                osm_id,
                                m.layer,
                                m.paint_rank,
                                GeomType::Point,
                                &point.geom_buf,
                                &point.attrs_buf,
                                &mut records,
                            );
                            count += 1;
                        });
                    }
                    count
                }
                FeatureGeometry::Way { coords, .. } => emit_point_or_centroid(
                    osm_id,
                    coords,
                    None,
                    &merc_bbox(coords),
                    m,
                    z_lo,
                    z_hi,
                    &mut records,
                    point,
                ),
                FeatureGeometry::Area { outer, inners, .. } => {
                    if m.geom_expect == GeomExpect::Point {
                        // The profile's plain point rules describe OSM nodes,
                        // not polygon labels. match_multipolygon uses explicit
                        // centroid/surface rules instead; do not invent a label.
                        return Ok(0);
                    }
                    emit_point_or_centroid(
                        osm_id,
                        outer,
                        Some(inners),
                        &merc_bbox(outer),
                        m,
                        z_lo,
                        z_hi,
                        &mut records,
                        point,
                    )
                }
                FeatureGeometry::AreaLabel { point: p } => {
                    emit_projected_point(osm_id, *p, m, z_lo, z_hi, &mut records, point)
                }
            })
        }
        GeomExpect::Line | GeomExpect::Polygon => {
            let (coords, inners) = match &geometry {
                FeatureGeometry::Node(_) | FeatureGeometry::AreaLabel { .. } => return Ok(0),
                FeatureGeometry::Way { coords, .. } => (*coords, None),
                FeatureGeometry::Area { outer, inners, .. } => {
                    if m.geom_expect == GeomExpect::Line {
                        // Boundary lines emit once per member way in phase12,
                        // with relation metadata from the boundary prescan.
                        // Assembled area rings must not draw those lines again.
                        return Ok(0);
                    }
                    (*outer, Some(*inners))
                }
            };
            let cap = if m.geom_expect == GeomExpect::Polygon {
                ctx.fanout_caps[m.layer as usize]
            } else {
                None
            };
            let bbox = merc_bbox(coords);
            let seam_line = match &geometry {
                FeatureGeometry::Way {
                    pins,
                    line_start_required: false,
                    ..
                } if m.geom_expect == GeomExpect::Line => canonical_seam_line(coords, pins, &bbox),
                _ => None,
            };
            let coords = seam_line
                .as_ref()
                .map_or(coords, |(points, _)| points.as_slice());
            let mut geometry = geometry;
            let mut count = 0;
            for shift in antimeridian_shifts_for_bbox(&bbox) {
                let shifted;
                let shifted_inners;
                let (coords, holes) = if shift == 0.0 {
                    (coords, inners)
                } else {
                    shifted = coords
                        .iter()
                        .map(|p| Point {
                            x: p.x + shift,
                            y: p.y,
                        })
                        .collect::<Vec<_>>();
                    shifted_inners = inners.map(|rings| {
                        rings
                            .iter()
                            .map(|ring| {
                                ring.iter()
                                    .map(|p| Point {
                                        x: p.x + shift,
                                        y: p.y,
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .collect::<Vec<_>>()
                    });
                    (shifted.as_slice(), shifted_inners.as_deref())
                };
                count += match &mut geometry {
                    FeatureGeometry::Node(_) | FeatureGeometry::AreaLabel { .. } => unreachable!(),
                    FeatureGeometry::Way {
                        pins,
                        line_start_required,
                        line,
                        polygon,
                        fanout,
                        ..
                    } => {
                        if m.geom_expect == GeomExpect::Line {
                            emit_line_feature(
                                osm_id,
                                coords,
                                seam_line
                                    .as_ref()
                                    .map_or(*pins, |(_, pins)| pins.as_slice()),
                                *line_start_required,
                                m,
                                z_lo,
                                z_hi,
                                &mut records,
                                line,
                            )
                        } else {
                            let count = emit_polygon_feature(
                                osm_id,
                                coords,
                                pins,
                                m,
                                z_lo,
                                z_hi,
                                &mut records,
                                polygon,
                                cap,
                                ctx.polygon_simplify_factor,
                            );
                            // Harvest before propagating, so a failure
                            // leaves no stale events in the scratch.
                            harvest_cap_events(&mut polygon.cap_events, fanout);
                            count?
                        }
                    }
                    FeatureGeometry::Area {
                        pins,
                        polygon,
                        fanout,
                        ..
                    } => {
                        let count = emit_multipolygon_feature(
                            osm_id,
                            coords,
                            holes.expect("area holes"),
                            Some(pins),
                            m,
                            z_lo,
                            z_hi,
                            &mut records,
                            polygon,
                            cap,
                            ctx.polygon_simplify_factor,
                        );
                        harvest_cap_events(&mut polygon.cap_events, fanout);
                        count?
                    }
                };
            }
            Ok(count)
        }
    }
}

// ---------------------------------------------------------------------------
// Feature emission helpers
// ---------------------------------------------------------------------------

#[hotpath::measure]
#[allow(clippy::too_many_arguments)]
fn emit_point_or_centroid(
    osm_id: u64,
    coords: &[Point],
    inners: Option<&[Vec<Point>]>,
    _bbox: &MercBbox,
    m: &LayerMatch,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut PointEmitScratch,
) -> u64 {
    if coords.is_empty() {
        return 0;
    }
    let use_surface = m.geom_expect != GeomExpect::Point
        && match m.layer.polygon_point_strategy() {
            Some(PolygonPointStrategy::CentroidIfConvex) => {
                inners.is_some_and(|holes| !holes.is_empty())
                    || !geometry::surface::is_convex(coords)
            }
            Some(PolygonPointStrategy::PointOnSurface) => true,
            Some(PolygonPointStrategy::Centroid) => false,
            None => m.geom_expect == GeomExpect::PolygonPointOnSurface,
        };
    let pt = if m.geom_expect == GeomExpect::Point {
        coords.first().copied()
    } else if use_surface {
        if let Some(holes) = inners {
            geometry::surface::point_on_surface_with_holes(coords, holes)
        } else {
            geometry::surface::point_on_surface(coords)
        }
    } else {
        geometry::surface::polygon_centroid(coords, inners.unwrap_or(&[]))
    };
    let Some(p) = pt else { return 0 };
    emit_projected_point(osm_id, p, m, z_lo, z_hi, records, scratch)
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments)]
fn emit_projected_point(
    osm_id: u64,
    mut p: Point,
    m: &LayerMatch,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut PointEmitScratch,
) -> u64 {
    p.x = wrap_unit_x(p.x);

    let cbbox = MercBbox {
        min_x: p.x,
        min_y: p.y,
        max_x: p.x,
        max_y: p.y,
    };
    let mut count: u64 = 0;
    for z in z_lo..=z_hi {
        encode_attrs_bytes(&mut scratch.attrs_buf, &m.attrs, z);
        geometry::tiles::for_each_tile_in_bbox(&cbbox, z, |tx, ty| {
            let tile_id = TileId::at(z, tx, ty);
            let (px, py) = geometry::projection::merc_to_tile_px(&p, tx, ty, z);
            mvt::encode_point(&mut scratch.geom_buf, px, py);
            push_sort_record(
                tile_id,
                osm_id,
                m.layer,
                m.paint_rank,
                GeomType::Point,
                &scratch.geom_buf,
                &scratch.attrs_buf,
                records,
            );
            count += 1;
        });
    }
    count
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments)]
// Visible only without the hotpath feature (the measure macro's wrapping
// masks it under --all-features).
#[allow(clippy::too_many_lines)]
fn emit_line_feature(
    osm_id: u64,
    merc: &[Point],
    preserve_vertex_mask: &[bool],
    start_required: bool,
    m: &LayerMatch,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut LineEmitScratch,
) -> u64 {
    let mut count: u64 = 0;
    scratch.pinned_idxs.clear();
    if start_required && !preserve_vertex_mask.first().copied().unwrap_or(false) {
        scratch.pinned_idxs.push(0);
    }
    scratch.pinned_idxs.extend(
        preserve_vertex_mask
            .iter()
            .enumerate()
            .filter_map(|(i, &keep)| keep.then_some(i)),
    );
    let mut run_for_zoom = |z: u8, simplified: &[Point]| {
        encode_attrs_bytes(&mut scratch.attrs_buf, &m.attrs, z);

        // Recompute bbox from simplified coords - at low zooms DP may reduce the
        // geometry to far fewer tiles than the original bbox suggests.
        let simp_bbox = merc_bbox(simplified);
        let buffered_bbox = geometry::tiles::buffered_line_bbox(&simp_bbox, z);
        let single_tile = geometry::tiles::is_single_tile(&buffered_bbox, z);

        // Skip min-size filtering at max zoom and for boundaries/streets
        let skip_size_filter =
            z >= MAX_ZOOM || m.layer == Layer::Boundaries || m.layer == Layer::Streets;
        geometry::tiles::for_each_tile_in_bbox(&buffered_bbox, z, |tx, ty| {
            if single_tile {
                // Fast path: bbox fits in one tile - clipping is a no-op.
                if simplified.len() < 2 {
                    return;
                }
                geometry::tiles::to_tile_coords_into(&mut scratch.tc_buf, simplified, tx, ty, z);
                if !skip_size_filter && geometry::simplify::line_is_subpixel(&scratch.tc_buf) {
                    return;
                }
                mvt::encode_linestring(&mut scratch.geom_buf, &scratch.tc_buf);
                if scratch.geom_buf.is_empty() {
                    return;
                }
                let tile_id = TileId::at(z, tx, ty);
                push_sort_record(
                    tile_id,
                    osm_id,
                    m.layer,
                    m.paint_rank,
                    GeomType::LineString,
                    &scratch.geom_buf,
                    &scratch.attrs_buf,
                    records,
                );
                count += 1;
            } else {
                let clip = ClipRect::for_tile(tx, ty, z, BUFFER_FRACTION);
                clip::for_each_clipped_segment(simplified, &clip, |segment| {
                    if segment.len() < 2 {
                        return;
                    }
                    geometry::tiles::to_tile_coords_into(&mut scratch.tc_buf, segment, tx, ty, z);
                    if !skip_size_filter && geometry::simplify::line_is_subpixel(&scratch.tc_buf) {
                        return;
                    }
                    mvt::encode_linestring(&mut scratch.geom_buf, &scratch.tc_buf);
                    if scratch.geom_buf.is_empty() {
                        return;
                    }
                    let tile_id = TileId::at(z, tx, ty);
                    push_sort_record(
                        tile_id,
                        osm_id,
                        m.layer,
                        m.paint_rank,
                        GeomType::LineString,
                        &scratch.geom_buf,
                        &scratch.attrs_buf,
                        records,
                    );
                    count += 1;
                });
            }
        });
    };

    // Short connecting ways (e.g. motorway junction links) are physically subpixel
    // at low zoom but must survive to maintain road network connectivity.
    let skip_bbox_check = m.layer == Layer::Boundaries || m.layer == Layer::Streets;
    // Every zoom below z14 simplifies the SOURCE at that zoom's tolerance, with
    // the pins (possibly none) required; z14 emits the source verbatim. Each
    // zoom is therefore a function of the source and the zoom alone, so the
    // window decides only which zooms run, and the deviation from the source
    // is bounded by that zoom's tolerance rather than accumulating down a
    // chain. This replaced a zoom-to-zoom cascade whose convergence skip read
    // the largest deviation among REMOVED points (at most the tolerance just
    // used, so below every coarser tolerance) as proof nothing more could go,
    // which skipped DP at every zoom after z13. With fixed source, anchors and
    // pins, a coarser tolerance only prunes the DP subdivision further, so an
    // empty result or a subpixel source stays so below and the breaks are safe.
    for z in (z_lo..=z_hi).rev() {
        if z >= MAX_ZOOM {
            run_for_zoom(z, merc);
            continue;
        }
        if !skip_bbox_check && geometry::simplify::merc_bbox_is_subpixel(merc, z) {
            break;
        }
        geometry::simplify::simplify_into_with_required(
            merc,
            geometry::simplify::simplify_tolerance(z),
            &scratch.pinned_idxs,
            &mut scratch.simplify_keep,
            &mut scratch.simplify_buf,
        );
        if scratch.simplify_buf.len() < 2 {
            break;
        }
        run_for_zoom(z, &scratch.simplify_buf);
    }
    count
}

/// A polygon copy whose coordinates the integer engine cannot represent emits
/// nothing and is counted; see `poly::space::Unrepresentable` for why that is a
/// property of the input rather than of the z14 grid.
fn count_unrepresentable_copy() {
    crate::telemetry::OSM_POLYGON
        .copy_unrepresentable
        .fetch_add(1, Ordering::Relaxed);
}

fn record_ring_cap_stats(stats: PyramidStats) {
    if stats != PyramidStats::default() {
        RING_CAP
            .partitions
            .fetch_add(stats.ring_cap_partitions, Ordering::Relaxed);
        RING_CAP
            .pieces
            .fetch_add(stats.ring_cap_pieces, Ordering::Relaxed);
    }
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn emit_polygon_feature(
    osm_id: u64,
    merc: &[Point],
    preserve_vertex_mask: &[bool],
    m: &LayerMatch,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut PolygonEmitScratch,
    fanout_cap: Option<NonZeroU32>,
    tol_scale: f64,
) -> Result<u64, RingCapError> {
    scratch.cap_events.clear();
    if merc.len() < 4 {
        return Ok(0);
    }
    fill_pin_keys_from_mask(merc, preserve_vertex_mask, &mut scratch.pin_keys);
    let has_pins = !scratch.pin_keys.is_empty();
    let quantized = if has_pins {
        let pin_keys = &scratch.pin_keys;
        quantize_polygon_pinned_into(
            merc,
            &[],
            OSM_POLYGON_MAX_Z,
            |p| pin_keys.contains(&merc_point_key(p)),
            &mut scratch.shape_base,
            &mut scratch.flags_base,
        )
    } else {
        quantize_polygon_into(merc, &[], OSM_POLYGON_MAX_Z, &mut scratch.shape_base)
    };
    if quantized.is_err() {
        count_unrepresentable_copy();
        return Ok(0);
    }
    if !has_pins {
        scratch
            .flags_base
            .fill_for_shape(&scratch.shape_base, |_, ring, flags| {
                flags.resize(ring.len(), false);
            });
    }
    if scratch.shape_base.is_empty() {
        return Ok(0);
    }
    fill_base_pins(
        &scratch.shape_base,
        &scratch.flags_base,
        &mut scratch.base_pins,
    );

    let Some((z_start, z_bottom)) = polygon_zoom_plan(
        &scratch.shape_base,
        merc,
        m,
        z_lo,
        z_hi,
        osm_id,
        fanout_cap,
        &mut scratch.cap_events,
    ) else {
        return Ok(0);
    };

    clear_attrs_cache(&mut scratch.attrs_by_zoom);
    let pins = (!scratch.base_pins.is_empty()).then_some(&scratch.base_pins);
    let dp_tol = |z| polygon_dp_tol(z, tol_scale);
    let min_area = |z| polygon_min_area(z, m.layer);
    let params = PyramidParams {
        zooms: PyramidZooms::new(OSM_POLYGON_MAX_Z, z_start, z_bottom)
            .expect("a polygon zoom plan lies inside the profile grid"),
        dp_tol: &dp_tol,
        min_area: &min_area,
        pins,
        tile_filter: None,
        simplifier: Simplifier::DouglasPeucker,
    };
    let mut count: u64 = 0;
    let attrs_by_zoom = &mut scratch.attrs_by_zoom;
    let pyramid = &mut scratch.pyramid;
    let mut sink = |PyramidCell { z, tx, ty }, geom: &[u32], _kind| {
        // Zooms above the window are constructed (see `polygon_zoom_plan`)
        // but not emitted.
        if z < z_lo {
            return;
        }
        let attrs_buf = attrs_by_zoom
            .get_mut(z as usize)
            .expect("OSM polygon zoom fits attr cache")
            .get_or_insert_with(|| {
                let mut buf = Vec::new();
                encode_attrs_bytes(&mut buf, &m.attrs, z);
                buf
            });
        let tile_id = TileId::at(z, tx, ty);
        push_sort_record(
            tile_id,
            osm_id,
            m.layer,
            m.paint_rank,
            GeomType::Polygon,
            geom,
            attrs_buf,
            records,
        );
        count += 1;
    };
    let emission = emit_shape_pyramid(&scratch.shape_base, &params, pyramid, &mut sink);
    record_ring_cap_stats(emission.stats);
    emission.result?;
    Ok(count)
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn emit_multipolygon_feature(
    osm_id: u64,
    outer: &[Point],
    inners: &[Vec<Point>],
    preserve_vertex_keys: Option<&FxHashSet<(i64, i64)>>,
    m: &LayerMatch,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    emit_scratch: &mut MultipolygonEmitScratch,
    fanout_cap: Option<NonZeroU32>,
    tol_scale: f64,
) -> Result<u64, RingCapError> {
    emit_scratch.cap_events.clear();
    let pinned = preserve_vertex_keys.filter(|k| !k.is_empty());
    let quantized = if let Some(keys) = pinned {
        quantize_polygon_pinned_into(
            outer,
            inners,
            OSM_POLYGON_MAX_Z,
            |p| relation_vertex_is_pinned(keys, p),
            &mut emit_scratch.shape_base,
            &mut emit_scratch.flags_base,
        )
    } else {
        quantize_polygon_into(
            outer,
            inners,
            OSM_POLYGON_MAX_Z,
            &mut emit_scratch.shape_base,
        )
    };
    if quantized.is_err() {
        count_unrepresentable_copy();
        return Ok(0);
    }
    if pinned.is_none() {
        emit_scratch
            .flags_base
            .fill_for_shape(&emit_scratch.shape_base, |_, ring, flags| {
                flags.resize(ring.len(), false);
            });
    }
    if emit_scratch.shape_base.is_empty() {
        return Ok(0);
    }
    fill_base_pins(
        &emit_scratch.shape_base,
        &emit_scratch.flags_base,
        &mut emit_scratch.base_pins,
    );

    let Some((z_start, z_bottom)) = polygon_zoom_plan(
        &emit_scratch.shape_base,
        outer,
        m,
        z_lo,
        z_hi,
        osm_id,
        fanout_cap,
        &mut emit_scratch.cap_events,
    ) else {
        return Ok(0);
    };

    clear_attrs_cache(&mut emit_scratch.attrs_by_zoom);
    let pins = (!emit_scratch.base_pins.is_empty()).then_some(&emit_scratch.base_pins);
    let dp_tol = |z| polygon_dp_tol(z, tol_scale);
    let min_area = |z| polygon_min_area(z, m.layer);
    let params = PyramidParams {
        zooms: PyramidZooms::new(OSM_POLYGON_MAX_Z, z_start, z_bottom)
            .expect("a polygon zoom plan lies inside the profile grid"),
        dp_tol: &dp_tol,
        min_area: &min_area,
        pins,
        tile_filter: None,
        simplifier: Simplifier::DouglasPeucker,
    };
    let mut count: u64 = 0;
    let attrs_by_zoom = &mut emit_scratch.attrs_by_zoom;
    let pyramid = &mut emit_scratch.pyramid;
    let mut sink = |PyramidCell { z, tx, ty }, geom: &[u32], _kind| {
        // Zooms above the window are constructed (see `polygon_zoom_plan`)
        // but not emitted.
        if z < z_lo {
            return;
        }
        let attrs_buf = attrs_by_zoom
            .get_mut(z as usize)
            .expect("OSM polygon zoom fits attr cache")
            .get_or_insert_with(|| {
                let mut buf = Vec::new();
                encode_attrs_bytes(&mut buf, &m.attrs, z);
                buf
            });
        let tile_id = TileId::at(z, tx, ty);
        push_sort_record(
            tile_id,
            osm_id,
            m.layer,
            m.paint_rank,
            GeomType::Polygon,
            geom,
            attrs_buf,
            records,
        );
        count += 1;
    };
    let emission = emit_shape_pyramid(&emit_scratch.shape_base, &params, pyramid, &mut sink);
    record_ring_cap_stats(emission.stats);
    emission.result?;
    Ok(count)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod antimeridian_tests {
    use super::*;

    #[test]
    fn crossing_closed_line_emits_identical_records_for_every_start() {
        let cycle = [
            Point::new(0.984375, 0.28125),
            Point::new(0.015625, 0.28125),
            Point::new(0.015625, 0.3125),
            Point::new(0.015625, 0.34375),
            Point::new(0.984375, 0.34375),
        ];
        let m = LayerMatch {
            layer: Layer::Streets,
            min_zoom: 0,
            geom_expect: GeomExpect::Line,
            paint_rank: 0,
            attrs: SmallVec::new(),
        };
        let ctx = EmitCtx {
            window: ZoomRange::new(2, 2).expect("valid zoom range"),
            fanout_caps: &[],
            polygon_simplify_factor: 1.0,
        };
        let emit = |start| {
            let mut ring = cycle.to_vec();
            ring.rotate_left(start);
            ring.push(ring[0]);
            let mut pins = vec![false, false, true, false, false];
            pins.rotate_left(start);
            pins.push(pins[0]);
            assert!(unwrap_antimeridian_path(&mut ring, true));
            let mut records = Vec::new();
            emit_match(
                42,
                FeatureGeometry::Way {
                    coords: &ring,
                    pins: &pins,
                    line_start_required: false,
                    line: &mut LineEmitScratch::new(),
                    polygon: &mut PolygonEmitScratch::new(),
                    fanout: &mut FanoutStats::new(),
                },
                &m,
                &ctx,
                &mut records,
                &mut PointEmitScratch::new(),
            )
            .expect("emit seam-crossing line");
            let mut records: Vec<_> = records.into_iter().map(|rec| (rec.key, rec.data)).collect();
            records.sort_unstable();
            records
        };
        let expected = emit(0);
        let mut tiles: Vec<_> = expected.iter().map(|(key, _)| key.tile().coord()).collect();
        tiles.sort_unstable();
        tiles.dedup();
        assert_eq!(tiles, vec![(2, 0, 1), (2, 3, 1)]);
        for start in 1..cycle.len() {
            assert_eq!(emit(start), expected, "rotated start {start}");
        }
    }

    #[test]
    fn winding_cycles_cut_at_the_canonical_start_and_keep_half_world_direction() {
        // The first edge crosses the seam. The second edge is exactly half a
        // world, even after the previous edge changes the offset.
        for (wrapped, lifted) in [
            ([0.875, 0.125, 0.625], [0.875, 1.125, 1.625]),
            ([0.125, 0.875, 0.375], [0.125, -0.125, -0.625]),
        ] {
            let ys = [0.25, 0.375, 0.5];
            for start in 0..wrapped.len() {
                let indices = (start..wrapped.len()).chain(0..=start);
                let mut ring: Vec<_> = indices
                    .clone()
                    .map(|i| Point::new(wrapped[i], ys[i]))
                    .collect();
                assert!(unwrap_antimeridian_path(&mut ring, true));
                for (point, i) in ring.iter().zip(indices) {
                    assert_eq!(point.x.to_bits(), f64::to_bits(lifted[i]));
                    assert_eq!(point.y.to_bits(), ys[i].to_bits());
                }
            }
        }
    }

    #[test]
    fn closed_line_without_an_antimeridian_crossing_keeps_source_order() {
        let original = [
            Point::new(0.75, 0.25),
            Point::new(0.25, 0.375),
            Point::new(0.5, 0.25),
            Point::new(0.75, 0.25),
        ];
        let mut ring = original;
        assert!(!unwrap_antimeridian_path(&mut ring, true));
        assert_eq!(
            ring.map(|p| (p.x.to_bits(), p.y.to_bits())),
            original.map(|p| (p.x.to_bits(), p.y.to_bits())),
        );
        assert!(canonical_seam_line(&ring, &[], &merc_bbox(&ring)).is_none());
    }
}
