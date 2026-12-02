//! Convert matched OSM features into sort records.

use smallvec::SmallVec;
use std::borrow::Cow;
use std::num::NonZeroU32;
use std::sync::atomic::Ordering;

use crate::geometry::line::{
    LineScratch,
    clip::{for_each_piece, for_each_piece_of},
    cover::line_cover,
    quantize::quantize_line,
    route::route,
    simplify::{build_levels, extract},
    tile::{line_is_subpixel, localize_piece, localize_point},
};
use crate::geometry::multipolygon::{BasePins, BasePolygon, Component, WORLD_BASE};
use crate::geometry::poly::IntPoint;
use crate::geometry::poly::frame::grid::{Cell, CellRange};

/// Line covers up to this many cells clip every segment against every cell;
/// larger ones route segments to cells first. Both give identical output.
const ROUTE_MIN_CELLS: u64 = 4;
use crate::geometry::poly::frame::{Base, cell::RingCapError};
use crate::geometry::poly::policy::{PolygonPolicy, Simplify, ZoomPolicy};
use crate::geometry::poly::polygon::PinnedRings;
use crate::geometry::poly::polygon::{ContourPool, PinSet, Rect};
use crate::geometry::poly::pyramid::{
    PyramidParams, PyramidScratch, PyramidZooms, TileAddr, emit_normalized_pyramid,
    emit_shape_pyramid,
};
use crate::geometry::poly::space::TILE_BUFFER_I32;
use crate::geometry::polygon::{ExtentUnits, RENDER_PX, WINDOW_DP_TOL};
use crate::geometry::tile_geom::{GeomView, TileGeomBuf};
use crate::geometry::{
    self, OSM_GRID,
    projection::{MercBbox, Point},
    tiles::merc_bbox,
};
#[cfg(test)]
use crate::mvt;
use crate::pipeline::stats::{CapEvent, FanoutStats};
use crate::shortbread::Attr;
use crate::shortbread::{
    GeomExpect, Layer, LayerMatch, MinAreaPolicy, OsmGeomType, PolygonPointStrategy,
};
use crate::sort::{self, LayerZoom, RecordTally};
use crate::telemetry::{PyramidProducer, record_pyramid_stats};
use crate::tiling::{MAX_ZOOM, TileId, ZOOM_COUNT, ZoomRange};
use crate::wire_format::{append_attrs_bytes, append_feature};

// ---------------------------------------------------------------------------
// World copies. Ways and relations share one admission rule on the z14
// base grid: every whole-world x shift whose copy meets the world is
// considered for emission, however far the lifted geometry reaches.
// ---------------------------------------------------------------------------

#[inline]
fn wrap_unit_x(x: f64) -> f64 {
    x.rem_euclid(1.0)
}

/// How far beyond the world a copy may lie and still be considered.
#[derive(Clone, Copy, Debug)]
enum CopyReach {
    /// Fills need the open world interior: MapLibre clips fills at tile
    /// edges, so a copy meeting the world only in a tile buffer adds no
    /// visible fill (the same policy as `prepare_root` in the pyramid).
    Interior,
    /// Lines need the closed world grown by this many base units on every
    /// side, so a line near the antimeridian also reaches the buffer of the
    /// edge tile across it.
    Buffered(i64),
}

impl CopyReach {
    /// The tile buffer at the window's lowest zoom bounds the buffer of every
    /// finer zoom, and simplification keeps source vertices, so a copy this
    /// excludes has no piece in any `line_cover` of the window.
    fn line(z_lo: u8) -> Self {
        Self::Buffered(i64::from(TILE_BUFFER_I32) << OSM_GRID.shift(z_lo))
    }

    fn admits(self, lo: i64, hi: i64) -> bool {
        match self {
            Self::Interior => hi > 0 && lo < WORLD_BASE,
            Self::Buffered(reach) => hi >= -reach && lo <= WORLD_BASE + reach,
        }
    }

    fn reach(self) -> i64 {
        match self {
            Self::Interior => 0,
            Self::Buffered(reach) => reach,
        }
    }
}

/// Copies beyond this many worlds put the base world's vertices (every lift
/// starts there) outside the overlay interval of 16 worlds each way, so they
/// are never representable and are not attempted, and not counted. An
/// attempted copy with any vertex rounding outside that interval is refused
/// whole by its emitter: a deliberate rendering limit for ways reaching
/// roughly 15 worlds beyond their visible world (the f64 lifted way is
/// already the wide source, checked per copy after its shift). See
/// reference/coordinates.md "Tile coordinates".
const MAX_WAY_SHIFT: i64 = 17;

/// Whole-world shifts of a lifted way whose copy meets the world under
/// `reach`. The test rounds the shifted Mercator extrema exactly as the
/// quantizer rounds the shifted copy, so it judges the box the emitter will
/// see. Rounding is monotone, so the extrema bound every vertex.
fn way_world_shifts(bbox: &MercBbox, reach: CopyReach) -> SmallVec<[f64; 3]> {
    let finite = [bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y]
        .iter()
        .all(|v| v.is_finite());
    if !finite {
        // The emitter refuses and counts the copy.
        return smallvec::smallvec![0.0];
    }
    #[allow(clippy::cast_precision_loss)]
    let world = WORLD_BASE as f64;
    #[allow(clippy::cast_possible_truncation)]
    let base = |v: f64| (v * world).round() as i64;
    let mut shifts = SmallVec::new();
    if !reach.admits(base(bbox.min_y), base(bbox.max_y)) {
        return shifts;
    }
    // Candidate range widened by the reach plus a rounding allowance; the
    // exact test below decides.
    #[allow(clippy::cast_precision_loss)]
    let slack = (reach.reach() + 1) as f64 / world;
    #[allow(clippy::cast_possible_truncation)]
    let first = ((-bbox.max_x - slack).floor() as i64 - 1).max(-MAX_WAY_SHIFT);
    #[allow(clippy::cast_possible_truncation)]
    let last = ((1.0 - bbox.min_x + slack).ceil() as i64 + 1).min(MAX_WAY_SHIFT);
    for k in first..=last {
        #[allow(clippy::cast_precision_loss)]
        let shift = k as f64;
        if reach.admits(base(bbox.min_x + shift), base(bbox.max_x + shift)) {
            shifts.push(shift);
        }
    }
    shifts
}

pub(crate) fn line_is_closed(points: &[Point]) -> bool {
    points.len() > 1
        && points
            .first()
            .zip(points.last())
            .is_some_and(|(first, last)| {
                first.x.to_bits() == last.x.to_bits() && first.y.to_bits() == last.y.to_bits()
            })
}

// ---------------------------------------------------------------------------
// Scratch types for geometry emission
// ---------------------------------------------------------------------------

/// One match's attribute bytes, serialized once per distinct visible set
/// and shared by every zoom, world copy and component the match emits.
/// An attribute is visible from its `from_zoom` up, so two zooms see the
/// same attributes exactly when no `from_zoom` falls between them: the
/// largest `from_zoom` at or below a zoom names its interval. Most matches
/// have one interval; streets have up to three.
pub(crate) struct AttrCache {
    buf: Vec<u8>,
    /// Per zoom, the start of its visibility interval.
    interval: [u8; ZOOM_COUNT],
    /// Per interval start, its encoded bytes in `buf`, filled on first use
    /// so an interval nothing emits at is never encoded.
    ranges: [Option<(usize, usize)>; ZOOM_COUNT],
}

impl AttrCache {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            interval: [0; ZOOM_COUNT],
            ranges: [None; ZOOM_COUNT],
        }
    }

    /// A cache started for one match, for tests driving an emitter directly.
    #[cfg(test)]
    pub(crate) fn for_match(attrs: &[Attr<'_>]) -> Self {
        let mut cache = Self::new();
        cache.reset(attrs);
        cache
    }

    /// Start a match. Every later lookup must pass the same `attrs`.
    ///
    /// This scans the attributes once per zoom. One pass collecting a
    /// bitmask of `from_zoom`s would give the same intervals; it is left
    /// undone because the scan is a few dozen L1 loads per match, invisible
    /// in every cell so far. Take it alongside an emission profile that
    /// shows `reset`.
    fn reset(&mut self, attrs: &[Attr<'_>]) {
        self.buf.clear();
        self.ranges = [None; ZOOM_COUNT];
        for (z, start) in (0u8..).zip(&mut self.interval) {
            *start = attrs
                .iter()
                .map(Attr::min_zoom)
                .filter(|&from| from <= z)
                .max()
                .unwrap_or(0);
        }
    }

    /// The bytes `encode_attrs_bytes` writes for `attrs` at `z`.
    fn for_zoom(&mut self, attrs: &[Attr<'_>], z: u8) -> &[u8] {
        let slot = &mut self.ranges[usize::from(self.interval[usize::from(z)])];
        let buf = &mut self.buf;
        let (start, end) = *slot.get_or_insert_with(|| {
            let start = buf.len();
            append_attrs_bytes(buf, attrs, z);
            (start, buf.len())
        });
        &self.buf[start..end]
    }
}

pub(crate) struct PointEmitScratch {
    tile_geom: TileGeomBuf,
    /// The current match's attributes, for every geometry kind.
    attrs: AttrCache,
}

impl PointEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            tile_geom: TileGeomBuf::default(),
            attrs: AttrCache::new(),
        }
    }
}

pub(crate) struct LineEmitScratch {
    tile_geom: TileGeomBuf,
    geometry: LineScratch,
}

impl LineEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            tile_geom: TileGeomBuf::default(),
            geometry: LineScratch::default(),
        }
    }
}

pub(crate) struct PolygonEmitScratch {
    pyramid: PyramidScratch<MAX_ZOOM>,
    base_pins: PinSet<Base<MAX_ZOOM>>,
    /// Quantized base polygon storage, recycled across features
    /// (H6: one fresh base polygon per feature was 5.2 GB per denmark build).
    base_pool: ContourPool,
    flags_base: PinnedRings,
}

impl PolygonEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            pyramid: PyramidScratch::new(),
            base_pins: PinSet::default(),
            base_pool: ContourPool::default(),
            flags_base: PinnedRings::default(),
        }
    }
}

pub(crate) struct MultipolygonEmitScratch {
    pyramid: PyramidScratch<MAX_ZOOM>,
    pub(crate) assembly: geometry::poly::IntEmitScratch,
}

impl MultipolygonEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            pyramid: PyramidScratch::new(),
            assembly: geometry::poly::IntEmitScratch::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Sort record push helper
// ---------------------------------------------------------------------------

/// One finished per-tile record per emitted tile, geometry clipped and
/// attributes copied in. Deferring that expansion (spatial feature packets
/// carrying geometry once per page, the pyramid descent resumed in an
/// assembly-side page worker) was weighed and refused on 2026-12-01
/// measurements: it moves the descent rather than removing it, and both
/// phases spend their CPU in geometry, not in record serialization.
/// Reopen only on a measured net byte saving at planet scale or a host
/// whose scratch capacity or bandwidth is the limit (reference/performance.md,
/// "The sort seam at planet, and why it stays").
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
        geom: GeomView<'_>,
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
        geom: GeomView<'_>,
        attrs_buf: &[u8],
    ) {
        self.inner
            .push_feature(key, self.feature_id.0, geom, attrs_buf);
    }
}

/// Test-only sink: every production emitter writes into a [`RecordSink`]
/// arena, so a boxed payload per record never reaches the pipeline. Tests
/// keep this impl because owned records are easier to assert over.
#[cfg(test)]
impl FeatureRecordSink for Vec<sort::SortRecord> {
    fn push_feature(
        &mut self,
        key: sort::SortKey,
        osm_id: u64,
        geom: GeomView<'_>,
        attrs_buf: &[u8],
    ) {
        let data = crate::wire_format::encode_feature(osm_id, geom, attrs_buf);
        self.push(sort::SortRecord { key, data });
    }
}

impl FeatureRecordSink for RecordSink {
    fn push_feature(
        &mut self,
        key: sort::SortKey,
        osm_id: u64,
        geom: GeomView<'_>,
        attrs_buf: &[u8],
    ) {
        let range = append_feature(&mut self.payload, osm_id, geom, attrs_buf);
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
    paint_rank: u16,
    geom: GeomView<'_>,
    attrs_buf: &[u8],
    records: &mut T,
) {
    let key = sort::SortKey::new(tile_id, layer, paint_rank);
    records.push_feature(key, osm_id, geom, attrs_buf);
}

struct OsmPolygonPolicy {
    min_area: MinAreaPolicy,
    tol_scale: f64,
}

impl PolygonPolicy for OsmPolygonPolicy {
    fn at(&self, z: u8) -> ZoomPolicy {
        let tol = if z >= MAX_ZOOM {
            ExtentUnits::new(0)
        } else {
            #[allow(clippy::cast_possible_truncation)]
            let units = (RENDER_PX.get() as f64 * self.tol_scale).round() as i64;
            ExtentUnits::new(units.max(0))
        };
        ZoomPolicy {
            simplify: if tol.get() == 0 {
                Simplify::None
            } else {
                Simplify::Dp { tol }
            },
            min_area: self.min_area.at(z),
            thin_window: tol > WINDOW_DP_TOL,
            convex_fast_path: tol.get() > 0,
        }
    }
}

fn osm_pyramid_params<'a>(
    z_start: u8,
    z_bottom: u8,
    pins: Option<&'a PinSet<Base<MAX_ZOOM>>>,
    policy: &'a OsmPolygonPolicy,
) -> PyramidParams<'a, MAX_ZOOM> {
    PyramidParams {
        grid: OSM_GRID,
        zooms: PyramidZooms::new(OSM_GRID, z_start, z_bottom)
            .expect("a polygon zoom plan lies inside the profile grid"),
        policy,
        pins,
        tile_filter: None,
        symbolic_fills: false,
    }
}

fn subpixel_at(bbox: Rect<Base<MAX_ZOOM>>, z: u8) -> bool {
    let dx = i128::from(bbox.max_x()) - i128::from(bbox.min_x());
    let dy = i128::from(bbox.max_y()) - i128::from(bbox.min_y());
    let pixel = i128::from(RENDER_PX.get()) << OSM_GRID.shift(z);
    z < MAX_ZOOM && dx * dx + dy * dy < pixel * pixel
}

fn polygon_z_start_base(bbox: Rect<Base<MAX_ZOOM>>, z_lo: u8, z_hi: u8) -> Option<u8> {
    (z_lo..=z_hi).find(|&z| !subpixel_at(bbox, z))
}

/// One shape of a polygon match as its fanout cap sees it: a quantized world
/// copy of a way, or a world copy of one relation component.
#[derive(Clone, Copy)]
struct CapShape {
    bbox: Rect<Base<MAX_ZOOM>>,
    z_start: u8,
}

impl CapShape {
    /// `None` when the shape has no zoom at or above `z_hi`, so it can
    /// neither emit nor count.
    fn new(bbox: Rect<Base<MAX_ZOOM>>, m: &LayerMatch<'_>, z_hi: u8) -> Option<Self> {
        polygon_z_start_base(bbox, m.min_zoom, MAX_ZOOM)
            .filter(|&z_start| z_start <= z_hi)
            .map(|z_start| Self { bbox, z_start })
    }
}

/// The fanout cap of one polygon match, evaluated over the whole match.
///
/// The unit is the match: every world copy of a way, and every world copy of
/// every component of a relation, together. At each zoom the count is the
/// number of distinct buffered bbox cover tiles over the shapes whose root
/// zoom has been reached. The first zoom whose count exceeds the cap ends the
/// match there and at every deeper zoom, even if a deeper count would fit
/// again: the 128-unit buffer is fixed in zoom space, so a buffer-only
/// neighbour can drop out one zoom down, and the cap bounds how far the
/// match descends rather than admitting zooms one by one.
///
/// The search starts at the earliest root, which comes from the layer range
/// and not the run window, so a raised window keeps the full build's
/// verdict. Returns the deepest admitted zoom; a floor above every shape's
/// root refuses the whole match. z0 has one tile and a cap is at least one,
/// so the first overflow is never z0. One `CapEvent` per suppressed window
/// zoom carries that zoom's union count.
fn match_cap_floor(
    shapes: &[CapShape],
    z_lo: u8,
    z_hi: u8,
    layer: Layer,
    osm_id: u64,
    cap: NonZeroU32,
    fanout: &mut FanoutStats,
) -> u8 {
    let Some(first) = shapes.iter().map(|shape| shape.z_start).min() else {
        return z_hi;
    };
    let cap = u64::from(cap.get());
    let mut covers = Vec::with_capacity(shapes.len());
    // Exact union count at `z`, or `None` when the plain sum of the covers
    // already fits the cap (the union cannot exceed the sum) and
    // `need_exact` is false.
    let mut count_at = |z: u8, need_exact: bool| {
        covers.clear();
        covers.extend(
            shapes
                .iter()
                .filter(|shape| shape.z_start <= z)
                .map(|shape| OSM_GRID.cover(shape.bbox, z, TILE_BUFFER_I32)),
        );
        let sum = covers.iter().map(|cover| cover.count()).sum::<u64>();
        (need_exact || sum > cap).then(|| CellRange::union_count(&covers))
    };
    let Some(trip) = (first..=z_hi).find(|&z| count_at(z, false).is_some_and(|n| n > cap)) else {
        return z_hi;
    };
    for z in trip.max(z_lo)..=z_hi {
        fanout.record_cap(CapEvent {
            at: LayerZoom::new(layer, z).expect("OSM polygon zooms are profile zooms"),
            bbox_tiles: count_at(z, true).expect("an exact count was requested"),
            osm_id,
        });
    }
    trip - 1
}

/// The zoom plan of one OSM polygon shape under a run's zoom window
/// `z_lo..=z_hi`, given its match's cap floor (`None` when uncapped).
///
/// Construction is canonical: the first zoom comes from the layer's own range
/// (`m.min_zoom..=MAX_ZOOM`), not the window, because the pyramid clips
/// every zoom from its root fragments and a root chosen inside a raised window
/// would reach that zoom along a different path than a full build does. Only
/// the descent's floor is cut at the window's top, which cannot change a
/// shallower zoom, and the sink drops zooms below the window. Returns
/// `(z_top, z_bottom)` for the pyramid, or `None` when the shape has no tile
/// in the window.
fn polygon_zoom_plan(
    bbox: Rect<Base<MAX_ZOOM>>,
    m: &LayerMatch<'_>,
    z_lo: u8,
    z_hi: u8,
    cap_floor: Option<u8>,
) -> Option<(u8, u8)> {
    // `z_lo..=z_hi` is the layer range already intersected with the window
    // (`emit_match`), so the layer's own bounds contain it.
    let z_start = polygon_z_start_base(bbox, m.min_zoom, MAX_ZOOM)?;
    let z_bottom = cap_floor.map_or(z_hi, |floor| floor.min(z_hi));
    (z_start <= z_bottom && z_bottom >= z_lo).then_some((z_start, z_bottom))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Per-invocation emission policy. Layer indices must have a configured cap slot.
pub(crate) struct EmitCtx<'a> {
    /// The run's zoom window: only zooms inside it are emitted.
    pub(crate) window: ZoomRange,
    pub(crate) fanout_caps: &'a [Option<NonZeroU32>; Layer::count()],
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
        /// The line is a cycle: its source endpoints are one OSM node (and
        /// so bit-identical in `coords`). Decided by the caller from node
        /// identity, never from coordinates: distinct endpoint nodes that
        /// share a location are an open line, simplified with both ends
        /// kept, because a connector may join either one. An unrolled
        /// winding way is open too. Polygons ignore this flag.
        closed: bool,
        crosses_seam: bool,
        line: &'a mut LineEmitScratch,
        polygon: &'a mut PolygonEmitScratch,
        fanout: &'a mut FanoutStats,
    },
    /// Every assembled component of one relation: a polygon match is one
    /// fanout-cap unit over all of them.
    Area {
        components: &'a [Component],
        polygon: &'a mut MultipolygonEmitScratch,
        fanout: &'a mut FanoutStats,
    },
    AreaLabel {
        point: &'a Point,
    },
}

/// A relation component's world copy at a nonzero `shift`, with its pins, or
/// `None` when the copy leaves the coordinate interval. Planning and emission
/// both call it, so the cap counts exactly the copies that emit.
fn relation_copy(component: &Component, shift: i64) -> Option<(BasePolygon, BasePins)> {
    let shape = component.polygon.translated_x(shift).ok()?;
    let mut pins = BasePins::default();
    pins.extend_translated(&component.pins, shift).ok()?;
    Some((shape, pins))
}

/// The only LayerMatch dispatch. A polygon match is planned whole before it
/// emits: its fanout cap sees every world copy and component at once
/// (`match_cap_floor`), then each shape emits in component-major,
/// copy-minor order.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn emit_match(
    osm_id: u64,
    geometry: FeatureGeometry<'_>,
    m: &LayerMatch<'_>,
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
    point.attrs.reset(&m.attrs);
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
                // Preserve the projected OSM node's world copy.
                FeatureGeometry::Node(p) => {
                    emit_point_in_world_copy(osm_id, *p, m, z_lo, z_hi, &mut records, point)
                }
                FeatureGeometry::Way { coords, .. } => {
                    emit_point_or_centroid(osm_id, coords, None, m, z_lo, z_hi, &mut records, point)
                }
                // Relation label layers arrive as `AreaLabel`, placed once
                // over all components. Plain point rules describe OSM nodes,
                // so an assembled area never invents a label here.
                FeatureGeometry::Area { .. } => 0,
                FeatureGeometry::AreaLabel { point: p } => {
                    emit_projected_point(osm_id, *p, m, z_lo, z_hi, &mut records, point)
                }
            })
        }
        GeomExpect::Line | GeomExpect::Polygon => {
            let cap = if m.geom_expect == GeomExpect::Polygon {
                ctx.fanout_caps[m.layer as usize]
            } else {
                None
            };
            match geometry {
                FeatureGeometry::Area {
                    components,
                    polygon,
                    fanout,
                } if m.geom_expect == GeomExpect::Polygon => {
                    let cap_floor = match cap {
                        None => None,
                        Some(cap) => {
                            let mut shapes = Vec::new();
                            for component in components {
                                for shift in relation_world_shifts(&component.polygon) {
                                    let bbox = if shift == 0 {
                                        component.polygon.bbox()
                                    } else if let Some((shape, _)) = relation_copy(component, shift)
                                    {
                                        shape.bbox()
                                    } else {
                                        continue;
                                    };
                                    shapes.extend(CapShape::new(bbox, m, z_hi));
                                }
                            }
                            Some(match_cap_floor(
                                &shapes, z_lo, z_hi, m.layer, osm_id, cap, fanout,
                            ))
                        }
                    };
                    let mut count = 0;
                    for component in components {
                        for shift in relation_world_shifts(&component.polygon) {
                            let shifted;
                            let (shape, pins) = if shift == 0 {
                                (&component.polygon, &component.pins)
                            } else if let Some(copy) = relation_copy(component, shift) {
                                shifted = copy;
                                (&shifted.0, &shifted.1)
                            } else {
                                count_unrepresentable_copy();
                                continue;
                            };
                            count += emit_multipolygon_feature(
                                osm_id,
                                shape,
                                pins,
                                m,
                                z_lo,
                                z_hi,
                                &mut records,
                                polygon,
                                &mut point.attrs,
                                cap_floor,
                                ctx.polygon_simplify_factor,
                            )?;
                        }
                    }
                    Ok(count)
                }
                FeatureGeometry::Way {
                    coords,
                    pins,
                    line_start_required,
                    closed,
                    crosses_seam,
                    line,
                    polygon,
                    fanout,
                } => {
                    let bbox = merc_bbox(coords);
                    debug_assert!(
                        !closed || line_is_closed(coords),
                        "a closed way's source endpoints must coincide"
                    );
                    let mut count = 0;
                    let reach = if m.geom_expect == GeomExpect::Line {
                        CopyReach::line(z_lo)
                    } else {
                        CopyReach::Interior
                    };
                    let shifts = way_world_shifts(&bbox, reach);
                    let copy_at = |shift: f64| -> Cow<'_, [Point]> {
                        if shift == 0.0 {
                            Cow::Borrowed(coords)
                        } else {
                            Cow::Owned(
                                coords
                                    .iter()
                                    .map(|p| Point::new(p.x + shift, p.y))
                                    .collect(),
                            )
                        }
                    };
                    let cap_floor = match cap {
                        None => None,
                        Some(cap) => {
                            // Plan from the same quantization emission runs;
                            // the pinned variant keeps the same points.
                            let mut shapes = SmallVec::<[CapShape; 3]>::new();
                            for &shift in &shifts {
                                let copy = copy_at(shift);
                                if copy.len() < 4 {
                                    continue;
                                }
                                if let Ok(Some(shape)) =
                                    OSM_GRID.quantize_into(&copy, &[], &mut polygon.base_pool)
                                {
                                    shapes.extend(CapShape::new(shape.bbox(), m, z_hi));
                                    polygon.base_pool.recycle(shape.into_storage());
                                }
                            }
                            Some(match_cap_floor(
                                &shapes, z_lo, z_hi, m.layer, osm_id, cap, fanout,
                            ))
                        }
                    };
                    for &shift in &shifts {
                        let copy = copy_at(shift);
                        let coords = &*copy;
                        if m.geom_expect == GeomExpect::Line {
                            count += emit_line_feature(
                                osm_id,
                                coords,
                                pins,
                                line_start_required,
                                closed,
                                crosses_seam,
                                m,
                                z_lo,
                                z_hi,
                                &mut records,
                                line,
                                &mut point.attrs,
                            );
                        } else {
                            count += emit_polygon_feature(
                                osm_id,
                                coords,
                                pins,
                                m,
                                z_lo,
                                z_hi,
                                &mut records,
                                polygon,
                                &mut point.attrs,
                                cap_floor,
                                ctx.polygon_simplify_factor,
                            )?;
                        }
                    }
                    Ok(count)
                }
                // Boundary lines emit once per member way in phase12, with
                // relation metadata from the boundary prescan, so assembled
                // areas never draw those lines again.
                _ => Ok(0),
            }
        }
    }
}

/// Base-grid shifts, in ascending order, of a relation component whose copy
/// meets the open world interior. Relations refuse a lift span of a world or
/// more, so at most two copies qualify.
fn relation_world_shifts(component: &BasePolygon) -> impl Iterator<Item = i64> + '_ {
    let bbox = component.bbox();
    let (lo, hi) = (i64::from(bbox.min_x()), i64::from(bbox.max_x()));
    let rows = CopyReach::Interior.admits(i64::from(bbox.min_y()), i64::from(bbox.max_y()));
    let first = (-hi).div_euclid(WORLD_BASE);
    let last = (WORLD_BASE - lo).div_euclid(WORLD_BASE);
    (first..=last)
        .map(|k| k * WORLD_BASE)
        .filter(move |&shift| rows && CopyReach::Interior.admits(lo + shift, hi + shift))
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
    m: &LayerMatch<'_>,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut PointEmitScratch,
) -> u64 {
    if coords.is_empty() {
        return 0;
    }
    let pt = if m.geom_expect == GeomExpect::Point {
        coords.first().copied()
    } else {
        // The same placement relations use, on the ring snapped to the base
        // grid (see `LabelPolygon`), so a sub-unit source change that leaves
        // the grid ring intact cannot move the label.
        let strategy = m.layer.polygon_point_strategy().unwrap_or(
            if m.geom_expect == GeomExpect::PolygonPointOnSurface {
                PolygonPointStrategy::PointOnSurface
            } else {
                PolygonPointStrategy::Centroid
            },
        );
        let polygon = geometry::multipolygon::LabelPolygon::snapped(coords, inners.unwrap_or(&[]));
        geometry::multipolygon::label_point(std::slice::from_ref(&polygon), strategy)
    };
    let Some(p) = pt else { return 0 };
    emit_projected_point(osm_id, p, m, z_lo, z_hi, records, scratch)
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments)]
fn emit_projected_point(
    osm_id: u64,
    mut p: Point,
    m: &LayerMatch<'_>,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut PointEmitScratch,
) -> u64 {
    p.x = wrap_unit_x(p.x);
    emit_point_in_world_copy(osm_id, p, m, z_lo, z_hi, records, scratch)
}

/// Encode one point at every zoom of the window. Ownership is the float
/// floor with world slack; the encoding is the shared base quantization,
/// rescaled and localized like every other OSM vertex.
fn emit_point_in_world_copy(
    osm_id: u64,
    p: Point,
    m: &LayerMatch<'_>,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut PointEmitScratch,
) -> u64 {
    let bbox = MercBbox::new(p.x, p.y, p.x, p.y);
    let Ok(base) = OSM_GRID.quantize_point(p) else {
        // The overlay interval spans 16 worlds each way, so an admitted point
        // is always representable.
        debug_assert!(geometry::tiles::tile_range(&bbox, 0).is_none());
        return 0;
    };
    let mut count: u64 = 0;
    for z in z_lo..=z_hi {
        let attrs = scratch.attrs.for_zoom(&m.attrs, z);
        geometry::tiles::for_each_tile_in_bbox(&bbox, z, |tx, ty| {
            let tile_id = TileId::at(z, tx, ty);
            let (px, py) = localize_point(base, z, tx, ty);
            scratch.tile_geom.point((px, py));
            push_sort_record(
                tile_id,
                osm_id,
                m.layer,
                m.paint_rank,
                scratch.tile_geom.view(),
                attrs,
                records,
            );
            count += 1;
        });
    }
    count
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments)]
fn emit_line_feature(
    osm_id: u64,
    merc: &[Point],
    preserve_vertex_mask: &[bool],
    start_required: bool,
    closed: bool,
    crosses_seam: bool,
    m: &LayerMatch<'_>,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut LineEmitScratch,
    attrs: &mut AttrCache,
) -> u64 {
    let LineScratch {
        base,
        simplified,
        dp,
        piece,
        tile,
        pairs,
    } = &mut scratch.geometry;
    // Whole-copy refusal is the policy even where the visible part fits:
    // keeping it would need the copy reduced before the i32 engine, with
    // its own simplification and line-identity rules (see MAX_WAY_SHIFT).
    if quantize_line(merc, preserve_vertex_mask, closed, start_required, base).is_err() {
        crate::telemetry::OSM_LINE
            .copy_unrepresentable
            .fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    // A copy that collapses onto one base point has nothing to draw. The
    // subpixel break below cannot see that for Boundaries and Streets.
    if base.points.len() < 2 {
        return 0;
    }
    // Clipping a loop from its source start can split a visible piece there.
    // Canonicalize the base cycle and move the pins with it.
    if crosses_seam && !start_required {
        base.canonicalize_cycle();
    }
    let source_bbox = base.bbox();
    // Short connecting ways (e.g. motorway junction links) are physically
    // subpixel at low zoom but must survive to keep the network connected.
    let skip_size_filter = m.layer.keeps_subpixel_lines();
    let mut count = 0;

    let mut built = false;

    // Every zoom below z14 simplifies the quantized SOURCE at that zoom's
    // tolerance, with the pins (possibly none) required; z14 emits the
    // source verbatim. Each zoom is therefore a function of the source and
    // the zoom alone, so the window decides only which zooms run, and the
    // deviation from the source is bounded by that zoom's tolerance rather
    // than accumulating down a chain. With fixed source, anchors and pins, a
    // coarser tolerance only prunes the DP subdivision further, so a
    // subpixel source or a simplified line under two points stays so at
    // every coarser zoom and both breaks are safe. The cover is taken from
    // the simplified bbox, which DP can shrink well below the source's.
    for z in (z_lo..=z_hi).rev() {
        let (line, bbox) = if z == MAX_ZOOM {
            (&*base, source_bbox)
        } else {
            if !skip_size_filter && subpixel_at(source_bbox, z) {
                break;
            }
            // One subdivision serves every zoom this copy simplifies, built
            // at the first (finest) of them: level `k` is zoom `z_lo + k`,
            // and a coarser zoom extracts only the vertices whose whole
            // ancestor path beat its tolerance.
            //
            // Other line matches of the same way rebuild this for their own
            // window. At a common shift and zoom they get identical geometry
            // (same source, pins, closure and start policy; a level is a
            // tolerance, which is a function of the absolute zoom), so a
            // way-local cache of base line and subdivision would be exact.
            // Refused on price (bygg, denmark locations hotpath, 2026-12):
            // `build_levels` summed 265 ms gross, 0.84% of `process_way_into`,
            // and this whole function 1.82 s, a gross envelope for any
            // sharing inside it; caller bbox and shift setup is unpriced but
            // a linear scan. Reopen only on a profile where line emission is
            // a material share of read CPU, after instrumenting
            // `quantize_line` and `build_levels` and counting line matches
            // per way with shared shifts and overlapping zooms.
            if !built {
                let mut tols = [0; MAX_ZOOM as usize];
                let levels = (z_lo..=z)
                    .zip(&mut tols)
                    .map(|(z, tol)| *tol = RENDER_PX.get() << OSM_GRID.shift(z))
                    .count();
                build_levels(base, &tols[..levels], dp);
                built = true;
            }
            extract(base, z - z_lo, simplified, dp);
            if simplified.points.len() < 2 {
                break;
            }
            (&*simplified, simplified.bbox())
        };
        let Some(cover) = line_cover(bbox, z) else {
            continue;
        };
        let attrs = attrs.for_zoom(&m.attrs, z);
        let mut emit_piece = |cell: Cell<MAX_ZOOM>, piece: &[IntPoint]| {
            let ends = localize_piece(piece, cell, tile);
            if tile.len() < 2 || (!skip_size_filter && z < MAX_ZOOM && line_is_subpixel(tile)) {
                return;
            }
            scratch.tile_geom.clear();
            if !scratch.tile_geom.push_line(tile.iter().copied(), ends) {
                return;
            }
            push_sort_record(
                TileId::at(z, cell.tx(), cell.ty()),
                osm_id,
                m.layer,
                m.paint_rank,
                scratch.tile_geom.view(),
                attrs,
                records,
            );
            count += 1;
        };
        // `segments` lists the segments that can meet the cell, ascending;
        // `None` walks them all.
        let mut clip_cell = |cell: Cell<MAX_ZOOM>, segments: Option<&[u64]>| {
            let rect = OSM_GRID.buffered_rect(cell);
            // Clipping is the identity on a line inside the buffered rect.
            if bbox.intersection(rect) == bbox {
                emit_piece(cell, &line.points);
            } else if let Some(segments) = segments {
                #[allow(clippy::cast_possible_truncation)]
                let indices = segments.iter().map(|&p| (p & 0xffff_ffff) as usize);
                for_each_piece_of(&line.points, indices, rect, piece, |p| emit_piece(cell, p));
            } else {
                for_each_piece(&line.points, rect, piece, |p| emit_piece(cell, p));
            }
        };
        // Small covers walk every cell; larger ones clip each cell against
        // only the segments routed to it, with identical output. See
        // `geometry/line/route.rs`.
        if cover.count() > ROUTE_MIN_CELLS && route(&line.points, cover, z, pairs) {
            let ((tx0, tx1), (ty0, _)) = cover.bounds();
            let width = u64::from(tx1 - tx0 + 1);
            for group in pairs.chunk_by(|a, b| a >> 32 == b >> 32) {
                let index = group[0] >> 32;
                #[allow(clippy::cast_possible_truncation)]
                let cell = cover.cell(tx0 + (index % width) as u32, ty0 + (index / width) as u32);
                clip_cell(cell, Some(group));
            }
        } else {
            for cell in cover.cells() {
                clip_cell(cell, None);
            }
        }
    }
    count
}

/// A polygon copy whose coordinates the integer engine cannot represent emits
/// nothing and is counted; see `poly::frame::grid::Unrepresentable` for why that is a
/// property of the input rather than of the z14 grid. For ways this is the
/// deliberate whole-copy limit described at `MAX_WAY_SHIFT`; relation
/// component copies count here too.
fn count_unrepresentable_copy() {
    crate::telemetry::OSM_POLYGON
        .copy_unrepresentable
        .fetch_add(1, Ordering::Relaxed);
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn emit_polygon_feature(
    osm_id: u64,
    merc: &[Point],
    preserve_vertex_mask: &[bool],
    m: &LayerMatch<'_>,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut PolygonEmitScratch,
    attrs: &mut AttrCache,
    cap_floor: Option<u8>,
    tol_scale: f64,
) -> Result<u64, RingCapError> {
    if merc.len() < 4 {
        return Ok(0);
    }
    scratch.base_pins.clear();
    // Every polygon match of a way quantizes its copy here and normalizes the
    // root again in `emit_shape_pyramid`. Preparing the copy once per way and
    // borrowing it across matches, as relations do, was refused on price
    // (bygg, denmark locations hotpath, 2026-12): 2,258 ways had more than
    // one polygon match, 2,259 extra calls of 4.55M; this quantization
    // averaged 176 ns and `normalize_root` 959 ns, so about 2.6 ms of the
    // 29.3 s of way processing. It is not a correctness question either: the
    // matches already quantize the same points with the same pins and
    // normalize at zero area. An output-neutral share would have to keep the
    // whole normalized batch (normalization can split or erase a ring) and
    // the pre-normalization bbox that zoom and cap planning read. Cap
    // planning in `emit_match` quantizes each copy once more when a fanout
    // cap is set; no production config sets one, so that is unpriced.
    // Reopen only if a representative workload puts repeated quantization
    // and root normalization near 1% of way CPU or on the way-phase critical
    // path; count polygon matches per way by layer pair first.
    let quantized = if !preserve_vertex_mask.contains(&true) {
        OSM_GRID.quantize_into(merc, &[], &mut scratch.base_pool)
    } else {
        OSM_GRID
            .quantize_pinned_into(
                merc,
                &[],
                &[preserve_vertex_mask],
                &mut scratch.base_pool,
                &mut scratch.flags_base,
            )
            .map(|pinned| {
                pinned.map(|p| {
                    scratch.base_pins.extend_from_pinned(&p);
                    p.unpin()
                })
            })
    };
    let shape_base = match quantized {
        Ok(Some(shape)) => shape,
        Ok(None) => return Ok(0),
        Err(_) => {
            count_unrepresentable_copy();
            return Ok(0);
        }
    };

    let Some((z_start, z_bottom)) = polygon_zoom_plan(shape_base.bbox(), m, z_lo, z_hi, cap_floor)
    else {
        scratch.base_pool.recycle(shape_base.into_storage());
        return Ok(0);
    };

    let pins = (!scratch.base_pins.is_empty()).then_some(&scratch.base_pins);
    let policy = OsmPolygonPolicy {
        min_area: m.layer.polygon_min_area(),
        tol_scale,
    };
    let params = osm_pyramid_params(z_start, z_bottom, pins, &policy);
    let mut count: u64 = 0;
    let pyramid = &mut scratch.pyramid;
    let mut sink = |TileAddr { z, tx, ty }, geom: GeomView<'_>, _kind| {
        // Zooms above the window are constructed (see `polygon_zoom_plan`)
        // but not emitted.
        if z < z_lo {
            return;
        }
        let attrs_buf = attrs.for_zoom(&m.attrs, z);
        let tile_id = TileId::at(z, tx, ty);
        push_sort_record(
            tile_id,
            osm_id,
            m.layer,
            m.paint_rank,
            geom,
            attrs_buf,
            records,
        );
        count += 1;
    };
    let emission = emit_shape_pyramid(&shape_base.source_view(), &params, pyramid, &mut sink);
    scratch.base_pool.recycle(shape_base.into_storage());
    record_pyramid_stats(PyramidProducer::Osm, emission.stats);
    emission.result?;
    Ok(count)
}

#[hotpath::measure]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn emit_multipolygon_feature(
    osm_id: u64,
    shape_base: &BasePolygon,
    pins: &BasePins,
    m: &LayerMatch<'_>,
    z_lo: u8,
    z_hi: u8,
    records: &mut impl FeatureRecordSink,
    emit_scratch: &mut MultipolygonEmitScratch,
    attrs: &mut AttrCache,
    cap_floor: Option<u8>,
    tol_scale: f64,
) -> Result<u64, RingCapError> {
    let Some((z_start, z_bottom)) = polygon_zoom_plan(shape_base.bbox(), m, z_lo, z_hi, cap_floor)
    else {
        return Ok(0);
    };

    let pins = (!pins.is_empty()).then_some(pins);
    let policy = OsmPolygonPolicy {
        min_area: m.layer.polygon_min_area(),
        tol_scale,
    };
    let params = osm_pyramid_params(z_start, z_bottom, pins, &policy);
    let mut count: u64 = 0;
    let pyramid = &mut emit_scratch.pyramid;
    let mut sink = |TileAddr { z, tx, ty }, geom: GeomView<'_>, _kind| {
        // Zooms above the window are constructed (see `polygon_zoom_plan`)
        // but not emitted.
        if z < z_lo {
            return;
        }
        let attrs_buf = attrs.for_zoom(&m.attrs, z);
        let tile_id = TileId::at(z, tx, ty);
        push_sort_record(
            tile_id,
            osm_id,
            m.layer,
            m.paint_rank,
            geom,
            attrs_buf,
            records,
        );
        count += 1;
    };
    let emission = emit_normalized_pyramid(shape_base, &params, pyramid, &mut sink);
    record_pyramid_stats(PyramidProducer::Osm, emission.stats);
    emission.result?;
    Ok(count)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod antimeridian_tests {
    use super::*;

    #[test]
    fn crossing_closed_way_identical_for_every_start_and_reversal() {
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
            fanout_caps: &[None; Layer::count()],
            polygon_simplify_factor: 1.0,
        };
        let emit = |start, reverse| {
            let mut ring = cycle.to_vec();
            let mut pins = vec![false, false, true, false, false];
            if reverse {
                ring.reverse();
                pins.reverse();
            }
            ring.rotate_left(start);
            ring.push(ring[0]);
            pins.rotate_left(start);
            pins.push(pins[0]);
            let coords: Vec<_> = ring.iter().map(crate::test_support::merc_as_e7).collect();
            let lift = geometry::multipolygon::lift_way(&coords, &mut ring, true);
            assert!(lift.crosses && lift.winding.is_none());
            let mut records = Vec::new();
            emit_match(
                42,
                FeatureGeometry::Way {
                    coords: &ring,
                    pins: &pins,
                    line_start_required: false,
                    closed: true,
                    crosses_seam: true,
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
        let expected = emit(0, false);
        let mut tiles: Vec<_> = expected.iter().map(|(key, _)| key.tile().coord()).collect();
        tiles.sort_unstable();
        tiles.dedup();
        assert_eq!(tiles, vec![(2, 0, 1), (2, 3, 1)]);
        // Line direction is encoded in the command stream. Each direction
        // must have one stable record sequence, with the same visible paths.
        let reversed = emit(0, true);
        for start in 1..cycle.len() {
            assert_eq!(emit(start, false), expected, "rotated start {start}");
            assert_eq!(emit(start, true), reversed, "reversed start {start}");
        }

        let visible_paths = |records: Vec<(_, Box<[u8]>)>| {
            let mut paths = Vec::new();
            for (key, bytes) in records {
                let layer = crate::test_support::decode_to_layer(&bytes);
                let mut points = mvt::decode::decode_positions(&layer.features()[0].geometry);
                if points.iter().cmp(points.iter().rev()).is_gt() {
                    points.reverse();
                }
                paths.push((key, points));
            }
            paths.sort_unstable();
            paths
        };
        assert_eq!(visible_paths(expected), visible_paths(reversed));
    }

    #[test]
    fn winding_closed_way_puts_discontinuity_at_canonical_start() {
        let original = [
            Point::new(0.125, 0.25),
            Point::new(0.375, 0.375),
            Point::new(0.875, 0.5),
        ];
        for start in 0..original.len() {
            let mut ring = original.to_vec();
            ring.rotate_left(start);
            ring.push(ring[0]);
            let coords: Vec<_> = ring.iter().map(crate::test_support::merc_as_e7).collect();
            let lift = geometry::multipolygon::lift_way(&coords, &mut ring, true);
            let winding = lift.winding.expect("the cycle winds the world");
            assert!(lift.crosses);
            assert_eq!(winding.worlds, 1);
            let anchor = (original.len() - start) % original.len();
            assert_eq!(winding.start, anchor);
            let predecessor = (anchor + original.len() - 1) % original.len();
            assert!((ring[anchor].x - ring[predecessor].x).abs() > 0.5);
            assert!(ring.iter().all(|p| (0.0..=1.0).contains(&p.x)));
            assert!(line_is_closed(&ring));
        }
    }

    /// A ring winding the world draws as the open line it travels, closing
    /// edge included, identically from every source start, never as the
    /// lifted plane's chord back across the world.
    #[test]
    fn winding_closed_way_unrolls_to_the_line_it_travels() {
        // Longitudes -170, -50, 70 at one latitude: every edge runs 120
        // degrees east, so the real closing edge is 70 to 190.
        let original = [
            Point::new(10.0 / 360.0, 0.375),
            Point::new(130.0 / 360.0, 0.375),
            Point::new(250.0 / 360.0, 0.375),
        ];
        let m = LayerMatch {
            layer: Layer::Boundaries,
            min_zoom: 0,
            geom_expect: GeomExpect::Line,
            paint_rank: 0,
            attrs: SmallVec::new(),
        };
        let ctx = EmitCtx {
            window: ZoomRange::new(2, 2).expect("valid zoom range"),
            fanout_caps: &[None; Layer::count()],
            polygon_simplify_factor: 1.0,
        };
        let emit = |start: usize| {
            let mut ring = original.to_vec();
            ring.rotate_left(start);
            ring.push(ring[0]);
            let mut pins = vec![false; ring.len()];
            // A closing-vertex pin folds into the first vertex.
            *pins.last_mut().expect("closing vertex") = true;
            let coords: Vec<_> = ring.iter().map(crate::test_support::merc_as_e7).collect();
            let lift = geometry::multipolygon::lift_way(&coords, &mut ring, true);
            let winding = lift.winding.expect("the cycle winds the world");
            let (mut line, mut line_pins) = (Vec::new(), Vec::new());
            geometry::multipolygon::unroll_winding(
                &ring,
                &pins,
                winding,
                false,
                &mut line,
                &mut line_pins,
            );
            assert_eq!(line.len(), original.len() + 1);
            assert!(
                line.windows(2)
                    .all(|e| (e[1].x - e[0].x - 1.0 / 3.0).abs() < 1e-9)
            );
            assert!(!line_is_closed(&line));
            let source_start = (original.len() - start) % original.len();
            let expected_pins: Vec<bool> = (0..=original.len())
                .map(|i| (source_start + i).is_multiple_of(original.len()))
                .collect();
            assert_eq!(line_pins, expected_pins, "start {start}");
            let mut records = Vec::new();
            emit_match(
                42,
                FeatureGeometry::Way {
                    coords: &line,
                    pins: &vec![false; line.len()],
                    line_start_required: false,
                    closed: false,
                    crosses_seam: false,
                    line: &mut LineEmitScratch::new(),
                    polygon: &mut PolygonEmitScratch::new(),
                    fanout: &mut FanoutStats::new(),
                },
                &m,
                &ctx,
                &mut records,
                &mut PointEmitScratch::new(),
            )
            .expect("emit winding line");
            let mut records: Vec<_> = records.into_iter().map(|rec| (rec.key, rec.data)).collect();
            records.sort_unstable();
            records
        };
        let expected = emit(0);
        let mut tiles: Vec<_> = expected.iter().map(|(key, _)| key.tile().coord()).collect();
        tiles.sort_unstable();
        tiles.dedup();
        // Every column of the z2 row, the closing edge's x in 0.69..1.03
        // included, appears once.
        assert_eq!(tiles, vec![(2, 0, 1), (2, 1, 1), (2, 2, 1), (2, 3, 1)]);
        for start in 1..original.len() {
            assert_eq!(emit(start), expected, "rotated start {start}");
        }
    }

    /// Tiles at z2 holding records of one lifted way emitted through the
    /// production dispatch.
    fn z2_way_tiles(coords: &[Point], geom_expect: GeomExpect) -> Vec<(u8, u32, u32)> {
        let m = LayerMatch {
            layer: if geom_expect == GeomExpect::Line {
                Layer::Streets
            } else {
                Layer::Buildings
            },
            min_zoom: 0,
            geom_expect,
            paint_rank: 0,
            attrs: SmallVec::new(),
        };
        let caps = [None; Layer::count()];
        let ctx = EmitCtx {
            window: ZoomRange::new(2, 2).expect("valid zoom range"),
            fanout_caps: &caps,
            polygon_simplify_factor: 1.0,
        };
        let mut records = Vec::new();
        emit_match(
            42,
            FeatureGeometry::Way {
                coords,
                pins: &vec![false; coords.len()],
                line_start_required: false,
                closed: line_is_closed(coords),
                crosses_seam: false,
                line: &mut LineEmitScratch::new(),
                polygon: &mut PolygonEmitScratch::new(),
                fanout: &mut FanoutStats::new(),
            },
            &m,
            &ctx,
            &mut records,
            &mut PointEmitScratch::new(),
        )
        .expect("emit way");
        let mut tiles: Vec<_> = records.iter().map(|rec| rec.key.tile().coord()).collect();
        tiles.sort_unstable();
        tiles.dedup();
        tiles
    }

    /// A lifted way reaching two worlds east keeps its far content: the leg
    /// past x = 2 shows in the base world through the -2 copy.
    #[test]
    fn way_reaching_two_worlds_out_keeps_its_far_content() {
        let step = 1.0 / 3.0;
        let mut line: Vec<Point> = (0..7)
            .map(|i| Point::new(10.0 / 360.0 + f64::from(i) * step, 0.375))
            .collect();
        // The last leg, x 1.69..2.03, runs into row 2.
        line[6].y = 0.625;
        let tiles = z2_way_tiles(&line, GeomExpect::Line);
        assert!(tiles.contains(&(2, 0, 2)), "{tiles:?}");
    }

    /// A line ending just short of the antimeridian continues into the
    /// buffer of the edge tile across it; one ending further away does not.
    /// A fill there adds no visible area, so it stays out of that tile.
    #[test]
    fn line_near_the_seam_reaches_the_edge_tile_buffer_and_fills_do_not() {
        let near = [Point::new(0.9, 0.375), Point::new(0.999, 0.375)];
        assert_eq!(
            z2_way_tiles(&near, GeomExpect::Line),
            vec![(2, 0, 1), (2, 3, 1)]
        );
        let far = [Point::new(0.9, 0.375), Point::new(0.99, 0.375)];
        assert_eq!(z2_way_tiles(&far, GeomExpect::Line), vec![(2, 3, 1)]);
        let fill = [
            Point::new(0.9, 0.3),
            Point::new(0.999, 0.3),
            Point::new(0.999, 0.4),
            Point::new(0.9, 0.4),
            Point::new(0.9, 0.3),
        ];
        assert_eq!(z2_way_tiles(&fill, GeomExpect::Polygon), vec![(2, 3, 1)]);
    }

    #[test]
    fn way_world_shifts_follow_reach_and_extent() {
        let bbox = |min_x, max_x| MercBbox {
            min_x,
            min_y: 0.1,
            max_x,
            max_y: 0.2,
        };
        let reach = CopyReach::line(2);
        assert_eq!(
            way_world_shifts(&bbox(0.99, 1.01), CopyReach::Interior).as_slice(),
            [-1.0, 0.0]
        );
        assert_eq!(
            way_world_shifts(&bbox(0.5, 0.999), reach).as_slice(),
            [-1.0, 0.0]
        );
        assert_eq!(
            way_world_shifts(&bbox(0.5, 0.999), CopyReach::Interior).as_slice(),
            [0.0]
        );
        assert_eq!(
            way_world_shifts(&bbox(-0.2, 2.03), CopyReach::Interior).as_slice(),
            [-2.0, -1.0, 0.0, 1.0]
        );
        // A copy touching the world only at its edge has no interior there.
        assert_eq!(
            way_world_shifts(&bbox(0.5, 1.0), CopyReach::Interior).as_slice(),
            [0.0]
        );
    }
}
