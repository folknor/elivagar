//! Shared polygon emission for OSM and ocean geometry.
//!
//! [`emit_shape_pyramid`] starts from a quantized shape. [`root_bisect`]
//! recursively halves the longer axis of its top-zoom tile range and clips
//! each half to its buffered rectangle. [`split_for_parallel`] can prepare
//! fragments for the cell entry point, [`emit_shape_pyramid_cell`]. Descent
//! clips fragments to buffered child cells on the base grid. [`emit_cell`]
//! rescales and emits per-zoom fragments, while [`emit_full_subtree`] handles
//! a cell and its descendants when the buffered cell is fully covered.
//!
//! MapLibre's `classifyRings` clamps each classified polygon at
//! [`MAX_FEATURE_RINGS`] (500) and silently drops excess rings. Before
//! encoding, a normalized shape over the cap is partitioned by bisecting its
//! buffered tile rectangle. The halves share the integer cut coordinate so
//! their pieces abut under NonZero fill. The cut retains small fragments
//! because area filtering has already run. The ring-cap census measures the
//! contour limit, and `scripts/validate/earcut-oracle.mjs` gates geometry and
//! MVT encoding changes on zero deviant polygons and misattached holes in
//! every polygon layer.

use super::boolean::{intersect_rect_into, normalize_into};
use super::clip_rect::intersect_shapes_with_rect;
use super::encode::{ConvexAdmission, Encodable, admit_convex, emit_full_tile, encode_tile_shape};
use super::polygon::{
    Fragment, Normalized, PinnedRings, Polygon, PolygonView, into_fragments, retag_empty,
};

use super::simplify::{
    build_edge_flags, simplify_pinned_dp, simplify_pinned_vw, thin_window_runs, vw_area_threshold,
};
use super::space::{
    IntRect, PyramidCell, RootRange, buffered_cell_rect_base, buffered_range_rect_base,
    buffered_tile_rect, grid_shift, rescale, split_rect, tile_cover,
};
use super::{IntEmitScratch, IntPoint};
#[cfg(test)]
use super::{RawPolygonFixture as Shape, RawPolygonFixtures as Shapes};
use crate::geometry::polygon::{Area, ExtentUnits, WINDOW_DP_TOL};
use crate::tile_model::consumer_limits::MAX_FEATURE_RINGS;
use crate::tiling::MAX_ZOOM;
use rustc_hash::FxHashSet;

// The ocean producer's output from this engine is cached world-wide in the
// durable ocean artifact (`ocean-build`, keyed by OCEAN_POLICY_VERSION in
// src/ocean/policy.rs). A change here that alters emitted bytes reaches artifact
// consumers only through a version bump - without it, existing artifacts
// keep key-validating and every artifact-active run serves the pre-change
// geometry while all standing gates stay green.
pub(crate) struct PyramidParams<'a> {
    pub zooms: PyramidZooms,
    pub dp_tol: &'a (dyn Fn(u8) -> ExtentUnits + Sync),
    pub min_area: &'a (dyn Fn(u8) -> Area + Sync),
    pub pins: Option<&'a FxHashSet<(i32, i32)>>,
    /// Ocean supplies this ownership predicate so artifact-interior cells are
    /// pruned before geometry work. OSM leaves it unset.
    pub tile_filter: Option<&'a (dyn Fn(PyramidCell) -> bool + Sync)>,
    pub simplifier: Simplifier,
}

/// The zooms one pyramid run works over: `grid` is the zoom whose pixel grid
/// the shape is quantized on, roots are chosen at `top`, and descent stops at
/// `bottom`, with `top <= bottom <= grid <= MAX_ZOOM`. The constructor is the
/// only check, so an ordering a caller got wrong is refused where it is built
/// rather than silently emitting nothing. The grid is bounded by the profile
/// top so the world spans at most `2^26` base units: that bounds tile sizes,
/// buffers and shifts, and with in-range cell indices every buffered rect
/// endpoint (at most `2^(grid+12) + 128 * 2^grid`) sits inside the overlay
/// engine's `2^30` interval. It does not bound shape coordinates, which are
/// unclamped and come from the input: quantization checks those itself
/// (`space::Unrepresentable`), before any `PyramidZooms` exists. A
/// validated grid-zoom newtype was considered for these `fits i32` sites and
/// not built: it would type the shift but not the coordinates or the cell
/// indices the same arithmetic also rests on, so it would claim a totality it
/// does not deliver; the grid belongs with the typed coordinate spaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PyramidZooms {
    grid: u8,
    top: u8,
    bottom: u8,
}

impl PyramidZooms {
    pub(crate) const fn new(grid: u8, top: u8, bottom: u8) -> Option<Self> {
        if top <= bottom && bottom <= grid && grid <= MAX_ZOOM {
            Some(Self { grid, top, bottom })
        } else {
            None
        }
    }

    pub(crate) const fn grid(self) -> u8 {
        self.grid
    }

    pub(crate) const fn top(self) -> u8 {
        self.top
    }

    pub(crate) const fn bottom(self) -> u8 {
        self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Simplifier {
    DouglasPeucker,
    Visvalingam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PyramidEmitKind {
    Fragment,
    FullFill,
}

/// Receives each emitted tile's encoded geometry. The tile travels as a
/// [`PyramidCell`] rather than a bare `(z, x, y)` triple so `x` and `y`
/// cannot be swapped at a sink; no wider `TileCoord` type exists because
/// everything past the sink addresses tiles by `TileId`.
pub(crate) type PyramidSink<'a> = &'a mut dyn FnMut(PyramidCell, &[u32], PyramidEmitKind);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PyramidStats {
    /// Normalized shapes successfully partitioned at the ring cap.
    pub ring_cap_partitions: u64,
    /// Pieces produced by those partitions.
    pub ring_cap_pieces: u64,
}

#[must_use]
pub(crate) struct PyramidEmission<T> {
    pub result: Result<T, RingCapError>,
    /// Includes completed partitions even if a later partition failed.
    pub stats: PyramidStats,
}

/// A shape over [`MAX_FEATURE_RINGS`] reached a clip rect too small to split.
///
/// This is an impossible in-memory state, proven at
/// `partition_shape_to_ring_cap`, so the run boundary classes it as an
/// internal invariant violation. It is a typed result rather than a panic so
/// that the failure carries its evidence and a defined exit class instead of
/// aborting a rayon worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RingCapError {
    /// The indivisible clip rect, in the shape's global zoom-z coordinates.
    pub rect: IntRect,
    /// Contours the piece carried, over [`MAX_FEATURE_RINGS`].
    pub contours: usize,
}

impl std::fmt::Display for RingCapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ring-cap partition reached an indivisible rect ({}, {})-({}, {}) with {} contours, \
             over the {MAX_FEATURE_RINGS}-ring cap",
            self.rect.min_x, self.rect.min_y, self.rect.max_x, self.rect.max_y, self.contours
        )
    }
}

impl std::error::Error for RingCapError {}

pub(crate) struct PyramidScratch {
    pub int: IntEmitScratch,
    batch_pool: Vec<Vec<Polygon<Fragment>>>,
    #[cfg(debug_assertions)]
    outstanding_fragments: usize,
    edge_flags: PinnedRings,
    flags_z: PinnedRings,
    source_pins_z: FxHashSet<(i32, i32)>,
}

impl PyramidScratch {
    pub(crate) fn new() -> Self {
        Self {
            int: IntEmitScratch::new(),
            batch_pool: Vec::new(),
            #[cfg(debug_assertions)]
            outstanding_fragments: 0,
            edge_flags: PinnedRings::default(),
            flags_z: PinnedRings::default(),
            source_pins_z: FxHashSet::default(),
        }
    }

    fn take_batch<St>(&mut self) -> Vec<Polygon<St>> {
        #[cfg(debug_assertions)]
        self.track_fragment();
        self.batch_pool.pop().map_or_else(Vec::new, retag_empty)
    }

    fn return_batch<St>(&mut self, mut shapes: Vec<Polygon<St>>) {
        #[cfg(debug_assertions)]
        {
            self.outstanding_fragments = self
                .outstanding_fragments
                .checked_sub(1)
                .expect("returning a pyramid fragment with none outstanding");
        }
        self.int.recycle_batch(&mut shapes);
        self.batch_pool.push(retag_empty(shapes));
    }

    #[cfg(debug_assertions)]
    fn track_fragment(&mut self) {
        self.outstanding_fragments += 1;
    }

    // Parallel frontier fragments leave this scratch and may be recycled by
    // a different worker. All other fragment buffers must have come back.
    #[cfg(debug_assertions)]
    fn finish_fragments(&mut self, handed_off: usize) {
        assert_eq!(
            self.outstanding_fragments, handed_off,
            "pyramid fragment buffers remain checked out"
        );
        self.outstanding_fragments = 0;
    }

    fn collect_source_pins_z(
        &mut self,
        shape: &Polygon<Fragment>,
        pins: &FxHashSet<(i32, i32)>,
        shift: u8,
    ) {
        self.source_pins_z.clear();
        if shift == 0 {
            self.source_pins_z.extend(
                shape
                    .rings()
                    .flat_map(|(_, ring)| ring)
                    .map(|p| (p.x, p.y))
                    .filter(|point| pins.contains(point)),
            );
            return;
        }

        // The first pass has finished with these masks. Project only the
        // source flags through the same rounding and vertex cleanup.
        let mut has_source_pin = false;
        let source = self.edge_flags.fill_for(shape, |_, ring, flags| {
            flags.extend(ring.iter().map(|p| {
                let pinned = pins.contains(&(p.x, p.y));
                has_source_pin |= pinned;
                pinned
            }));
        });
        if !has_source_pin {
            return;
        }
        if let Some(projected) = rescale(
            source,
            shift,
            self.int.overlay.contour_pool(),
            &mut self.flags_z,
        ) {
            self.source_pins_z
                .extend(projected.pinned_points().map(|p| (p.x, p.y)));
            self.int.recycle_polygon(projected.unpin());
        }
    }
}

pub(crate) fn emit_shape_pyramid(
    shape_base: &impl PolygonView,
    params: &PyramidParams<'_>,
    scratch: &mut PyramidScratch,
    sink: PyramidSink<'_>,
) -> PyramidEmission<()> {
    let mut stats = PyramidStats::default();
    if shape_base.ring_count() == 0 {
        #[cfg(debug_assertions)]
        scratch.finish_fragments(0);
        return PyramidEmission {
            result: Ok(()),
            stats,
        };
    }

    let mut roots = root_fragments(shape_base, params, scratch).into_iter();
    while let Some((cell, frag)) = roots.next() {
        if let Err(err) = descend(cell, frag, params, scratch, sink, &mut stats) {
            for (_, frag) in roots {
                scratch.return_batch(frag);
            }
            #[cfg(debug_assertions)]
            scratch.finish_fragments(0);
            return PyramidEmission {
                result: Err(err),
                stats,
            };
        }
    }
    #[cfg(debug_assertions)]
    scratch.finish_fragments(0);
    PyramidEmission {
        result: Ok(()),
        stats,
    }
}

pub(crate) struct FrontierItem {
    cell: PyramidCell,
    fragments: Vec<Polygon<Fragment>>,
}

pub(crate) fn emit_shape_pyramid_cell(
    item: FrontierItem,
    params: &PyramidParams<'_>,
    scratch: &mut PyramidScratch,
    sink: PyramidSink<'_>,
) -> PyramidEmission<()> {
    let FrontierItem {
        cell,
        fragments: frag,
    } = item;
    let mut stats = PyramidStats::default();
    // This fragment enters from the parallel frontier and is now ours to recycle.
    #[cfg(debug_assertions)]
    scratch.track_fragment();
    let result = if cell.z < params.zooms.top() || cell.z > params.zooms.bottom() {
        scratch.return_batch(frag);
        Ok(())
    } else {
        descend(cell, frag, params, scratch, sink, &mut stats)
    };
    #[cfg(debug_assertions)]
    scratch.finish_fragments(0);
    PyramidEmission { result, stats }
}

pub(crate) fn split_for_parallel(
    shape_base: &impl PolygonView,
    params: &PyramidParams<'_>,
    target_items: usize,
    scratch: &mut PyramidScratch,
    sink: PyramidSink<'_>,
) -> PyramidEmission<Vec<FrontierItem>> {
    let mut stats = PyramidStats::default();
    if shape_base.ring_count() == 0 {
        #[cfg(debug_assertions)]
        scratch.finish_fragments(0);
        return PyramidEmission {
            result: Ok(Vec::new()),
            stats,
        };
    }

    let target = target_items.max(1);
    let mut items = root_fragments(shape_base, params, scratch);
    // Expand items one level at a time - largest fragment first - until
    // the pool is large enough for the parallel fan-out AND no item is
    // oversized. Expansion emits the expanded cell (and resolves
    // full/empty subtrees inline), so the returned items' subtrees are
    // disjoint and complete. The oversize rule exists for the straggler
    // tail: one dense-coastline cell must not become a near-second work
    // item while every other worker idles.
    const OVERSIZED_FRAGMENT_VERTICES: usize = 8192;
    loop {
        let need_count = items.len() < target;
        let Some(idx) = items
            .iter()
            .enumerate()
            .filter(|(_, (c, frag))| {
                c.z < params.zooms.bottom()
                    && (need_count || shapes_vertices(frag) > OVERSIZED_FRAGMENT_VERTICES)
            })
            .max_by_key(|(_, (_, frag))| shapes_vertices(frag))
            .map(|(i, _)| i)
        else {
            break;
        };
        let (cell, frag) = items.swap_remove(idx);
        if !cell_is_owned(cell, params) {
            scratch.return_batch(frag);
            continue;
        }
        if is_full_buffered_cell(&frag, params.zooms.grid(), cell) {
            emit_full_subtree(cell, params, scratch, sink);
            scratch.return_batch(frag);
            continue;
        }
        if let Err(err) = emit_cell(cell, &frag, params, scratch, sink, &mut stats) {
            scratch.return_batch(frag);
            for (_, frag) in items {
                scratch.return_batch(frag);
            }
            #[cfg(debug_assertions)]
            scratch.finish_fragments(0);
            return PyramidEmission {
                result: Err(err),
                stats,
            };
        }
        for child in children(cell) {
            let mut child_frag = scratch.take_batch();
            intersect_shapes_with_rect(
                &mut scratch.int,
                &frag,
                buffered_cell_rect_base(params.zooms.grid(), child),
                &mut child_frag,
            );
            if child_frag.is_empty() {
                scratch.return_batch(child_frag);
            } else {
                items.push((child, child_frag));
            }
        }
        scratch.return_batch(frag);
    }
    #[cfg(debug_assertions)]
    scratch.finish_fragments(items.len());
    PyramidEmission {
        result: Ok(items
            .into_iter()
            .map(|(cell, fragments)| FrontierItem { cell, fragments })
            .collect()),
        stats,
    }
}

fn root_fragments(
    shape_base: &impl PolygonView,
    params: &PyramidParams<'_>,
    scratch: &mut PyramidScratch,
) -> Vec<(PyramidCell, Vec<Polygon<Fragment>>)> {
    let mut normalized = scratch.take_batch();
    let root_shape = Polygon::copy_from_view(shape_base, scratch.int.overlay.contour_pool());
    normalize_into(&mut scratch.int, root_shape, Area::ZERO, &mut normalized);
    // An empty batch is the only way to have no bbox.
    let Some(bbox) = batch_bbox(&normalized) else {
        scratch.return_batch(normalized);
        return Vec::new();
    };
    let mut normalized = into_fragments(normalized);
    let grid = params.zooms.grid();
    let top = params.zooms.top();
    // MapLibre clips unshifted fills at tile edges, so a neighboring root
    // that meets the polygon only in its buffer adds no visible fill.
    let (tx_min, tx_max, ty_min, ty_max) = tile_cover(bbox, grid, top, 0);
    let range = RootRange {
        tx0: tx_min,
        tx1: tx_max,
        ty0: ty_min,
        ty1: ty_max,
    };
    if tx_min == tx_max && ty_min == ty_max {
        // Bisection will emit this root without a cut. World-clamped tile
        // indices can hide coordinates beyond the root's buffered bounds.
        let rect = buffered_range_rect_base(grid, top, range);
        if bbox.min_x < rect.min_x
            || bbox.max_x > rect.max_x
            || bbox.min_y < rect.min_y
            || bbox.max_y > rect.max_y
        {
            let mut clipped = scratch.take_batch();
            intersect_shapes_with_rect(&mut scratch.int, &normalized, rect, &mut clipped);
            scratch.return_batch(normalized);
            normalized = clipped;
        }
    }
    let mut roots = Vec::new();
    root_bisect(range, normalized, params, scratch, &mut roots);
    roots
}

/// Recursive quadrant bisection of the top-zoom cell range: cuts the shape set
/// with buffered RANGE rects, halving the longer axis each level -
/// O(V log cells) total noding instead of the O(V x cells) of clipping the
/// whole shape once per root cell. The cut identity holds because a child
/// range's buffered rect is a subset of its parent's (same buffer, subset
/// range), same argument as the per-cell descent.
fn root_bisect(
    range: RootRange,
    frag: Vec<Polygon<Fragment>>,
    params: &PyramidParams<'_>,
    scratch: &mut PyramidScratch,
    out: &mut Vec<(PyramidCell, Vec<Polygon<Fragment>>)>,
) {
    if frag.is_empty() {
        scratch.return_batch(frag);
        return;
    }
    if range.tx0 == range.tx1 && range.ty0 == range.ty1 {
        out.push((
            PyramidCell {
                z: params.zooms.top(),
                tx: range.tx0,
                ty: range.ty0,
            },
            frag,
        ));
        return;
    }
    let (a, b) = if range.tx1 - range.tx0 >= range.ty1 - range.ty0 {
        let mid = range.tx0 + (range.tx1 - range.tx0) / 2;
        (
            RootRange { tx1: mid, ..range },
            RootRange {
                tx0: mid + 1,
                ..range
            },
        )
    } else {
        let mid = range.ty0 + (range.ty1 - range.ty0) / 2;
        (
            RootRange { ty1: mid, ..range },
            RootRange {
                ty0: mid + 1,
                ..range
            },
        )
    };
    for half in [a, b] {
        let mut half_frag = scratch.take_batch();
        intersect_shapes_with_rect(
            &mut scratch.int,
            &frag,
            buffered_range_rect_base(params.zooms.grid(), params.zooms.top(), half),
            &mut half_frag,
        );
        root_bisect(half, half_frag, params, scratch, out);
    }
    scratch.return_batch(frag);
}

fn descend(
    cell: PyramidCell,
    frag: Vec<Polygon<Fragment>>,
    params: &PyramidParams<'_>,
    scratch: &mut PyramidScratch,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError> {
    if frag.is_empty() {
        scratch.return_batch(frag);
        return Ok(());
    }

    if !cell_is_owned(cell, params) {
        scratch.return_batch(frag);
        return Ok(());
    }

    if is_full_buffered_cell(&frag, params.zooms.grid(), cell) {
        emit_full_subtree(cell, params, scratch, sink);
        scratch.return_batch(frag);
        return Ok(());
    }

    let mut result = emit_cell(cell, &frag, params, scratch, sink, stats);
    if result.is_ok() && cell.z < params.zooms.bottom() {
        for child in children(cell) {
            let mut child_frag = scratch.take_batch();
            intersect_shapes_with_rect(
                &mut scratch.int,
                &frag,
                buffered_cell_rect_base(params.zooms.grid(), child),
                &mut child_frag,
            );
            result = descend(child, child_frag, params, scratch, sink, stats);
            if result.is_err() {
                break;
            }
        }
    }
    scratch.return_batch(frag);
    result
}

fn emit_cell(
    cell: PyramidCell,
    frag: &[Polygon<Fragment>],
    params: &PyramidParams<'_>,
    scratch: &mut PyramidScratch,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError> {
    let shift = grid_shift(params.zooms.grid(), cell.z);
    let dp_tol = (params.dp_tol)(cell.z);
    let min_area = (params.min_area)(cell.z);
    for shape in frag {
        let edges = build_edge_flags(shape, params, cell, &mut scratch.edge_flags);
        let pool = scratch.int.overlay.contour_pool();
        let Some(pinned) = rescale(edges, shift, pool, &mut scratch.flags_z) else {
            continue;
        };
        let simplified = match params.simplifier {
            Simplifier::DouglasPeucker => {
                simplify_pinned_dp(pinned, dp_tol, pool, &mut scratch.int.dp)
            }
            Simplifier::Visvalingam => {
                simplify_pinned_vw(pinned, vw_area_threshold(dp_tol), pool, &mut scratch.int.vw)
            }
        };
        let Some(simplified) = simplified else {
            continue;
        };
        let mut shape_z = simplified.unpin();
        // Hard window pins kept full-resolution coastline in every edge
        // strip, measured as +34-38% coastal layer bytes on norway. Thin the
        // pinned window runs with a second DP at WINDOW_DP_TOL while
        // retaining source junctions. Window runs drop to 2-unit fidelity.
        // Cross-side seam drift is bounded by 2 zoom units (sub-pixel at
        // render) instead of zero; the seam-window test budget matches. This runs for VW too because dp_tol controls this
        // supplemental pass, not the selected primary simplifier. The strict
        // gate stays dp_tol > WINDOW_DP_TOL; seam-deferral layers stay verbatim.
        if dp_tol > WINDOW_DP_TOL {
            let source_pins_z = if let Some(pins) = params.pins {
                scratch.collect_source_pins_z(shape, pins, shift);
                (!scratch.source_pins_z.is_empty()).then_some(&scratch.source_pins_z)
            } else {
                None
            };
            let Some(thinned) = thin_window_runs(
                shape_z,
                cell,
                source_pins_z,
                &mut scratch.edge_flags,
                scratch.int.overlay.contour_pool(),
                &mut scratch.int.dp,
            ) else {
                continue;
            };
            shape_z = thinned;
        }

        if dp_tol.get() > 0 {
            match admit_convex(&shape_z, min_area) {
                ConvexAdmission::Encode(encodable) => {
                    encode_tile_shape(
                        encodable,
                        cell.tx,
                        cell.ty,
                        &mut scratch.int,
                        &mut |tx, ty, geom| {
                            emit_fragment(sink, cell.z, tx, ty, geom);
                        },
                    );
                    scratch.int.recycle_polygon(shape_z);
                    continue;
                }
                ConvexAdmission::Discard => {
                    scratch.int.recycle_polygon(shape_z);
                    continue;
                }
                ConvexAdmission::Normalize => {}
            }
        }

        let mut normalized = scratch.take_batch();
        normalize_into(&mut scratch.int, shape_z, min_area, &mut normalized);
        let result = emit_normalized(cell, &mut normalized, scratch, sink, stats);
        scratch.return_batch(normalized);
        result?;
    }
    Ok(())
}

/// Encode one cell's normalized shapes, partitioning any over the ring cap.
///
/// Each normalized shape encodes as one polygon geometry, which is one
/// classified polygon in MapLibre - so the ring cap binds here and nowhere
/// downstream. Shapes at or under the cap (all but a handful worldwide) take
/// the plain path untouched.
fn emit_normalized(
    cell: PyramidCell,
    normalized: &mut Vec<Polygon<Normalized>>,
    scratch: &mut PyramidScratch,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError> {
    let encode =
        |scratch: &mut PyramidScratch, shapes: &[Polygon<Normalized>], sink: PyramidSink<'_>| {
            for tile_shape in shapes {
                encode_tile_shape(
                    Encodable::normalized(tile_shape),
                    cell.tx,
                    cell.ty,
                    &mut scratch.int,
                    &mut |tx, ty, geom| {
                        emit_fragment(sink, cell.z, tx, ty, geom);
                    },
                );
            }
        };
    if !normalized
        .iter()
        .any(|s| s.ring_count() > MAX_FEATURE_RINGS)
    {
        encode(scratch, normalized, sink);
        return Ok(());
    }
    let mut capped = scratch.take_batch();
    let result = enforce_ring_cap(
        scratch,
        normalized,
        buffered_tile_rect(cell.tx, cell.ty),
        &mut capped,
        stats,
    );
    // Nothing of a failing cell is emitted: the run is about to fail.
    if result.is_ok() {
        encode(scratch, &capped, sink);
    }
    scratch.return_batch(capped);
    result
}

/// Hand one encoded fragment to the sink. `tx`/`ty` are the tile the encoder
/// reports, kept rather than re-read from the cell being descended.
fn emit_fragment(sink: PyramidSink<'_>, z: u8, tx: u32, ty: u32, geom: &[u32]) {
    sink(PyramidCell { z, tx, ty }, geom, PyramidEmitKind::Fragment);
}

/// Move every shape of `normalized` into `out`, partitioning the ones over
/// [`MAX_FEATURE_RINGS`] so no emitted shape exceeds the cap. `rect` is the
/// shapes' clip rect in the same global zoom-z coordinates they are held in.
/// Count each partition and its pieces once the partition succeeds.
fn enforce_ring_cap(
    scratch: &mut PyramidScratch,
    normalized: &mut Vec<Polygon<Normalized>>,
    rect: IntRect,
    out: &mut Vec<Polygon<Normalized>>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError> {
    let mut pending = normalized.drain(..);
    let result = pending.try_for_each(|shape| {
        if shape.ring_count() > MAX_FEATURE_RINGS {
            let before = out.len();
            partition_shape_to_ring_cap(scratch, shape, rect, out)?;
            stats.ring_cap_partitions = stats.ring_cap_partitions.wrapping_add(1);
            let pieces = u64::try_from(out.len() - before).unwrap_or(u64::MAX);
            stats.ring_cap_pieces = stats.ring_cap_pieces.wrapping_add(pieces);
        } else {
            out.push(shape);
        }
        Ok(())
    });
    if result.is_err() {
        for shape in pending {
            scratch.int.recycle_polygon(shape);
        }
    }
    result
}

/// Split one over-cap shape into pieces that each carry at most
/// [`MAX_FEATURE_RINGS`] contours, by recursive bisection of its clip rect.
///
/// A shape here is one outer plus N holes, which MapLibre groups into a
/// single classified polygon and then clamps to the 500 largest rings - so a
/// 510-hole ocean tile silently loses its smallest islands in every
/// MapLibre-semantics consumer. Only geometric partition fixes that: no
/// reordering or re-nesting keeps all the rings in one polygon.
///
/// The cut halves are `[min, mid]` and `[mid, max]` on the longer axis (ties
/// split x), both CLOSED at the shared integer coordinate `mid`, so the two
/// sides carry bit-identical cut vertices and abut seamlessly under nonzero
/// fill. Clipping runs at `min_area = 0`: island survival was already decided
/// by `normalize_into` upstream, and re-deciding it here would drop geometry
/// the partition is supposed to preserve. Pieces land in `out` in
/// depth-first, low-half-first order, which keeps two runs byte-identical.
fn partition_shape_to_ring_cap(
    scratch: &mut PyramidScratch,
    shape: Polygon<Normalized>,
    rect: IntRect,
    out: &mut Vec<Polygon<Normalized>>,
) -> Result<(), RingCapError> {
    // Unreachable, and why. The only external call passes the buffered tile
    // rect, thousands of units on a side, which always splits. split_rect
    // fails only for a rect whose longer side is under 2 units, and a
    // recursive call reaches such a rect only with a piece that
    // `intersect_rect_into` just produced against it. That clip always runs
    // the overlay (no single-contour fast path). A clip edge of unit length
    // carries no integer crossing except its corners, and a corner snaps to
    // itself, so no subject endpoint outside the rect can win a snap there:
    // every output vertex is one of the rect's at most 4 corners, leaving at
    // most 6 distinct segments. The overlay merges coincident segments and
    // extracts contours by visiting each graph link once, so no segment is
    // shared by two contours, and each contour needs 3 - at most 2 contours
    // before collinear cleanup, which never adds one. So a piece over the cap
    // cannot be here. It is a typed error rather than an expect so the
    // impossible state carries its evidence to an internal exit class;
    // emitting the over-cap shape instead would be exactly the silent ring
    // drop in MapLibre this partition exists to end.
    let Some((low, high)) = split_rect(rect) else {
        let contours = shape.ring_count();
        scratch.int.recycle_polygon(shape);
        return Err(RingCapError { rect, contours });
    };
    let mut result = Ok(());
    for half in [low, high] {
        let mut pieces = scratch.take_batch();
        intersect_rect_into(&mut scratch.int, &shape, half, Area::ZERO, &mut pieces);
        let mut pending = pieces.drain(..);
        result = pending.try_for_each(|piece| {
            if piece.ring_count() > MAX_FEATURE_RINGS {
                partition_shape_to_ring_cap(scratch, piece, half, out)
            } else {
                out.push(piece);
                Ok(())
            }
        });
        // The drain still owns any pieces left after a recursive error.
        for piece in pending {
            scratch.int.recycle_polygon(piece);
        }
        scratch.return_batch(pieces);
        if result.is_err() {
            break;
        }
    }
    scratch.int.recycle_polygon(shape);
    result
}

fn emit_full_subtree(
    cell: PyramidCell,
    params: &PyramidParams<'_>,
    scratch: &mut PyramidScratch,
    sink: PyramidSink<'_>,
) {
    if !cell_is_owned(cell, params) {
        return;
    }
    emit_full_tile(
        cell.tx,
        cell.ty,
        &mut scratch.int,
        &mut |out_tx, out_ty, geom| {
            sink(
                PyramidCell {
                    z: cell.z,
                    tx: out_tx,
                    ty: out_ty,
                },
                geom,
                PyramidEmitKind::FullFill,
            );
        },
    );
    if cell.z < params.zooms.bottom() {
        for child in children(cell) {
            emit_full_subtree(child, params, scratch, sink);
        }
    }
}

fn cell_is_owned(cell: PyramidCell, params: &PyramidParams<'_>) -> bool {
    match params.tile_filter {
        Some(filter) => filter(cell),
        None => true,
    }
}

fn children(cell: PyramidCell) -> [PyramidCell; 4] {
    let z = cell.z + 1;
    let tx = cell.tx * 2;
    let ty = cell.ty * 2;
    [
        PyramidCell { z, tx, ty },
        PyramidCell { z, tx: tx + 1, ty },
        PyramidCell { z, tx, ty: ty + 1 },
        PyramidCell {
            z,
            tx: tx + 1,
            ty: ty + 1,
        },
    ]
}

fn shapes_vertices(shapes: &[Polygon<Fragment>]) -> usize {
    shapes.iter().map(Polygon::vertex_count).sum()
}

fn batch_bbox<St>(shapes: &[Polygon<St>]) -> Option<IntRect> {
    shapes.iter().map(Polygon::bbox).reduce(|a, b| IntRect {
        min_x: a.min_x.min(b.min_x),
        min_y: a.min_y.min(b.min_y),
        max_x: a.max_x.max(b.max_x),
        max_y: a.max_y.max(b.max_y),
    })
}

fn is_full_buffered_cell(frag: &[Polygon<Fragment>], maxz: u8, cell: PyramidCell) -> bool {
    let [polygon] = frag else {
        return false;
    };
    if !polygon.holes().is_empty() || polygon.outer().len() != 4 {
        return false;
    }
    let rect = buffered_cell_rect_base(maxz, cell);
    let ring = polygon.outer();
    let corners = [
        IntPoint::new(rect.min_x, rect.min_y),
        IntPoint::new(rect.max_x, rect.min_y),
        IntPoint::new(rect.max_x, rect.max_y),
        IntPoint::new(rect.min_x, rect.max_y),
    ];
    // Both directions: every ring point is a corner AND every corner is
    // present. A degenerate 4-point ring repeating a corner must not
    // classify as full - it would emit an entire subtree of full tiles
    // for a sliver.
    if !ring.iter().all(|p| corners.contains(p)) || !corners.iter().all(|c| ring.contains(c)) {
        return false;
    }
    debug_assert_eq!(polygon.bbox(), rect);
    true
}

#[cfg(test)]
mod tests {
    use super::super::encode::encode_tile_shape as encode_typed_shape;
    use super::super::space::shape_bbox;

    fn encode_tile_shape(
        shape: &Shape,
        tx: u32,
        ty: u32,
        scratch: &mut IntEmitScratch,
        sink: &mut dyn FnMut(u32, u32, &[u32]),
    ) {
        let polygon = Polygon::from_cleaned(shape.clone());
        encode_typed_shape(Encodable::normalized(&polygon), tx, ty, scratch, sink);
    }

    #[test]
    fn convex_admission_three_outcomes() {
        let convex = Polygon::from_legacy(shape(&[(0, 0), (4, 0), (4, 4), (0, 4)], &[]))
            .expect("convex fixture");
        assert!(matches!(
            admit_convex(&convex, Area::from_u64(16)),
            ConvexAdmission::Encode(_)
        ));
        assert!(matches!(
            admit_convex(&convex, Area::from_u64(17)),
            ConvexAdmission::Discard
        ));
        let concave = Polygon::from_legacy(shape(&[(0, 0), (4, 0), (1, 1), (4, 4), (0, 4)], &[]))
            .expect("concave fixture");
        assert!(matches!(
            admit_convex(&concave, Area::ZERO),
            ConvexAdmission::Normalize
        ));
    }

    #[test]
    fn encoder_outer_failure_emits_nothing() {
        let malformed = Polygon::from_cleaned(vec![
            vec![p(0, 0), p(4, 0), p(0, 0)],
            vec![p(1, 1), p(1, 2), p(2, 1)],
        ]);
        encode_typed_shape(
            Encodable::normalized(&malformed),
            0,
            0,
            &mut IntEmitScratch::new(),
            &mut |_, _, _| panic!("a malformed outer cannot emit its hole"),
        );
    }

    fn frontier_fixture(cell: PyramidCell, raw: Shapes) -> FrontierItem {
        let normalized = raw.into_iter().map(Polygon::from_cleaned).collect();
        FrontierItem {
            cell,
            fragments: into_fragments(normalized),
        }
    }

    use super::super::Contour;
    use super::super::boolean::{intersect_rect, normalize};
    use super::super::ring::{point_in_contour, signed_area_2x};
    use super::super::space::{rescale_shape, tile_origin};
    use super::super::test_support::{p, shape, xor_shapes_area};
    use super::*;
    use crate::geometry::polygon::{self, RingOrientation};
    use crate::geometry::projection::Point;
    use crate::mvt::decode::polygon_rings;
    use crate::test_support::next_random;
    use std::collections::BTreeMap;

    fn params<const TOL: i64>(maxz: u8, z_top: u8, z_bottom: u8) -> PyramidParams<'static> {
        PyramidParams {
            zooms: PyramidZooms::new(maxz, z_top, z_bottom).expect("test pyramid zooms"),
            dp_tol: &|_| ExtentUnits::new(TOL),
            min_area: &|_| Area::ZERO,
            pins: None,
            tile_filter: None,
            simplifier: Simplifier::DouglasPeucker,
        }
    }

    fn property_below(state: &mut u64, upper: u32) -> u32 {
        u32::try_from(next_random(state) % u64::from(upper)).expect("bounded random value fits u32")
    }

    fn property_ring(points: &[(u32, u32)], reverse: bool) -> Vec<Point> {
        let mut ring: Vec<_> = points
            .iter()
            .map(|&(x, y)| Point {
                x: (4096.0 + f64::from(x)) / 16_384.0,
                y: (4096.0 + f64::from(y)) / 16_384.0,
            })
            .collect();
        if reverse {
            ring.reverse();
        }
        ring
    }

    fn random_quantized_polygon(state: &mut u64, hole_count: usize) -> Shape {
        const GRID_SIDE: u32 = 24;
        let min_x = 300 + property_below(state, 160);
        let min_y = 300 + property_below(state, 160);
        let max_x = 3796 - property_below(state, 160);
        let max_y = 3796 - property_below(state, 160);
        let cut = 80 + property_below(state, 100);
        let outer = property_ring(
            &[
                (min_x + cut, min_y),
                (max_x - cut, min_y),
                (max_x, min_y + cut),
                (max_x, max_y - cut),
                (max_x - cut, max_y),
                (min_x + cut, max_y),
                (min_x, max_y - cut),
                (min_x, min_y + cut),
            ],
            next_random(state) & 1 != 0,
        );

        let safe_min_x = min_x + 2 * cut;
        let safe_min_y = min_y + 2 * cut;
        let safe_max_x = max_x - 2 * cut;
        let safe_max_y = max_y - 2 * cut;
        let slot_width = (safe_max_x - safe_min_x) / GRID_SIDE;
        let slot_height = (safe_max_y - safe_min_y) / GRID_SIDE;
        let mut slots: Vec<u32> = (0..GRID_SIDE * GRID_SIDE).collect();
        for index in (1..slots.len()).rev() {
            let range = u64::try_from(index).expect("slot index fits u64") + 1;
            let swap = usize::try_from(next_random(state) % range).expect("slot index fits usize");
            slots.swap(index, swap);
        }

        let mut holes = Vec::with_capacity(hole_count);
        for slot in slots.into_iter().take(hole_count) {
            let slot_x = slot % GRID_SIDE;
            let slot_y = slot / GRID_SIDE;
            let x0 = safe_min_x
                + slot_x * slot_width
                + slot_width / 4
                + property_below(state, (slot_width / 8).max(1));
            let y0 = safe_min_y
                + slot_y * slot_height
                + slot_height / 4
                + property_below(state, (slot_height / 8).max(1));
            let width = slot_width / 3 + property_below(state, (slot_width / 8).max(1));
            let height = slot_height / 3 + property_below(state, (slot_height / 8).max(1));
            holes.push(property_ring(
                &[
                    (x0, y0),
                    (x0 + width, y0),
                    (x0 + width, y0 + height),
                    (x0, y0 + height),
                ],
                next_random(state) & 1 != 0,
            ));
        }

        super::super::space::quantize_polygon(&outer, &holes, PROPERTY_GRID)
            .expect("valid property polygon")
            .into_storage()
    }

    /// The property suite quantizes at grid zoom 6 and emits z0-z6, so every
    /// zoom coarser than the grid (z0-z5) goes through a nonzero pinned rescale. The
    /// generator keeps its shapes inside the z2 tile (1, 1), which bounds the
    /// descent to that tile's subtree: 256 cells at z6.
    const PROPERTY_GRID: u8 = 6;

    fn decoded_contour(ring: &[(i32, i32)]) -> Vec<IntPoint> {
        ring.iter().map(|&(x, y)| p(x, y)).collect()
    }

    #[test]
    fn seeded_quantized_pyramids_decode_with_polygon_ring_invariants() {
        // Every tolerance below, at, and above WINDOW_DP_TOL, crossed with
        // min-area off and on, is scheduled explicitly rather than sampled.
        // The ring invariants hold for any parameters because emit_cell
        // normalizes after rescale and simplification; the every-zoom-emits
        // check is a fixture property instead, true because the generator's
        // outer stays several hundred units wide at z0, far above these
        // tolerances and this area threshold.
        const TOLERANCES: [i64; 4] = [0, 2, 4, 16];
        const MIN_AREAS: [u64; 2] = [0, 16];
        const OVER_CAP_CASE: usize = 24;
        let mut seed = 0xbb67_ae85_84ca_a73b;

        for case in 0..=OVER_CAP_CASE {
            // The over-cap case runs at zero tolerance and area so no hole
            // can be dropped below the cap before the partition sees it.
            let (tol, area) = if case == OVER_CAP_CASE {
                (0, 0)
            } else {
                (
                    TOLERANCES[case % TOLERANCES.len()],
                    MIN_AREAS[(case / TOLERANCES.len()) % MIN_AREAS.len()],
                )
            };
            let dp_tol = move |_: u8| ExtentUnits::new(tol);
            let min_area = move |_: u8| Area::from_u64(area);
            let params = PyramidParams {
                zooms: PyramidZooms::new(PROPERTY_GRID, 0, PROPERTY_GRID)
                    .expect("test pyramid zooms"),
                dp_tol: &dp_tol,
                min_area: &min_area,
                pins: None,
                tile_filter: None,
                simplifier: Simplifier::DouglasPeucker,
            };
            let hole_count = if case == OVER_CAP_CASE {
                501
            } else {
                usize::try_from(property_below(&mut seed, 25)).expect("hole count fits usize")
            };
            let shape_base = random_quantized_polygon(&mut seed, hole_count);
            assert!(!shape_base.is_empty(), "case {case} quantizes to a polygon");
            assert!(
                polygon::ring_orientation(signed_area_2x(&shape_base[0]))
                    == Some(RingOrientation::Positive),
                "case {case} puts a positive outer in slot zero"
            );
            for hole in &shape_base[1..] {
                assert_eq!(
                    polygon::ring_orientation(signed_area_2x(hole)),
                    Some(RingOrientation::Negative),
                    "case {case} hole winding"
                );
                assert!(
                    hole.iter()
                        .all(|point| point_in_contour(point.x, point.y, &shape_base[0])),
                    "case {case} quantized hole remains inside its outer"
                );
            }

            let mut scratch = PyramidScratch::new();
            let mut emitted = Vec::new();
            emit_shape_pyramid(&shape_base, &params, &mut scratch, &mut |cell, geom, _| {
                emitted.push((cell, geom.to_vec()));
            })
            .result
            .expect("emission succeeds");
            for z in 0..=PROPERTY_GRID {
                assert!(
                    emitted.iter().any(|(cell, _)| cell.z == z),
                    "case {case} emits polygon geometry at z{z}"
                );
            }
            if case == OVER_CAP_CASE {
                // The shape lies inside one z2 tile, so every hole reaches a
                // single z2 cell; more than one geometry there is the ring-cap
                // partition, not ordinary tile subdivision.
                let z2: Vec<_> = emitted.iter().filter(|(cell, _)| cell.z == 2).collect();
                assert!(
                    z2.iter().all(|(cell, _)| (cell.tx, cell.ty) == (1, 1)),
                    "over-cap input stays in z2 tile 1/1"
                );
                assert!(z2.len() > 1, "over-cap input is partitioned at z2");
            }

            for (_, geometry) in emitted {
                let rings = polygon_rings(&geometry);
                assert!(!rings.is_empty(), "case {case} decodes polygon rings");
                assert!(
                    rings.len() <= MAX_FEATURE_RINGS,
                    "case {case} emitted {} rings, over the {MAX_FEATURE_RINGS} cap",
                    rings.len()
                );
                let outer = decoded_contour(&rings[0]);
                assert!(
                    polygon::ring_orientation(signed_area_2x(&outer))
                        == Some(RingOrientation::Positive),
                    "case {case} has a positive outer in decoded slot zero"
                );
                for hole in &rings[1..] {
                    let hole = decoded_contour(hole);
                    assert!(
                        polygon::ring_orientation(signed_area_2x(&hole))
                            == Some(RingOrientation::Negative),
                        "case {case} decoded hole winding"
                    );
                    assert!(
                        hole.iter()
                            .all(|point| point_in_contour(point.x, point.y, &outer)),
                        "case {case} decoded hole remains inside its outer"
                    );
                }
            }
        }
    }

    #[test]
    fn contained_hole_surviving_a_collapsed_outer_emits_nothing() {
        // At shift 4 the outer rounds to (0,0), (4,4), (4,4) and dies while
        // the strictly contained hole rounds to the valid triangle (2,2),
        // (2,3), (3,3). The hole must not be promoted into slot 0. Both rings
        // are translated by a multiple of 16, which leaves the rounding
        // unchanged, into the interior of z2 tile 1/1 at grid zoom 6.
        const OFFSET: i32 = 16 * 6000;
        let at = |points: &[(i32, i32)]| -> Vec<(i32, i32)> {
            points
                .iter()
                .map(|&(x, y)| (x + OFFSET, y + OFFSET))
                .collect()
        };
        let outer = at(&[(0, 0), (64, 64), (64, 71)]);
        let hole = at(&[(38, 39), (39, 41), (41, 42)]);
        let shape = shape(&outer, &[hole.as_slice()]);
        assert_eq!(
            polygon::ring_orientation(signed_area_2x(&shape[0])),
            Some(RingOrientation::Positive)
        );
        assert_eq!(
            polygon::ring_orientation(signed_area_2x(&shape[1])),
            Some(RingOrientation::Negative)
        );
        assert!(
            shape[1]
                .iter()
                .all(|point| point_in_contour(point.x, point.y, &shape[0]))
        );

        let emitted = collect_pyramid(&shape, &params::<0>(PROPERTY_GRID, 0, PROPERTY_GRID));
        assert!(
            emitted.keys().all(|&(z, _, _)| z > 2),
            "a collapsed outer emits nothing at or above z2"
        );
        assert!(
            emitted.keys().any(|&(z, _, _)| z == PROPERTY_GRID),
            "the unrescaled shape still emits at grid zoom"
        );
    }

    fn collect_pyramid(
        shape: &Shape,
        params: &PyramidParams<'_>,
    ) -> BTreeMap<(u8, u32, u32), Vec<u32>> {
        let mut scratch = PyramidScratch::new();
        let mut out = BTreeMap::new();
        emit_shape_pyramid(
            shape,
            params,
            &mut scratch,
            &mut |PyramidCell { z, tx, ty }, geom, _kind| {
                out.entry((z, tx, ty))
                    .or_insert_with(Vec::new)
                    .extend_from_slice(geom);
            },
        )
        .result
        .expect("emission succeeds");
        out
    }

    #[test]
    fn pyramid_window_thinning_keeps_source_junctions_on_both_grids() {
        let junction = (1025, 2049);
        let source = shape(
            &[(128, 512), (2048, 512), (2048, 2048), junction, (128, 2048)],
            &[],
        );
        let pins = [junction].into_iter().collect::<FxHashSet<_>>();

        for (z, expected) in [(0, (513, 1025)), (1, junction)] {
            let key = (z, 0, 0);
            let unpinned = params::<16>(1, z, z);
            let plain = collect_pyramid(&source, &unpinned);
            assert!(!polygon_rings(&plain[&key])[0].contains(&expected));

            let pinned = PyramidParams {
                pins: Some(&pins),
                ..unpinned
            };
            let protected = collect_pyramid(&source, &pinned);
            assert!(polygon_rings(&protected[&key])[0].contains(&expected));
        }
    }

    fn collect_direct(
        shape_base: &Shape,
        params: &PyramidParams<'_>,
    ) -> BTreeMap<(u8, u32, u32), Vec<u32>> {
        let mut scratch = IntEmitScratch::new();
        let mut out = BTreeMap::new();
        for z in params.zooms.top()..=params.zooms.bottom() {
            let shift = grid_shift(params.zooms.grid(), z);
            let Some(shape_z) = rescale_shape(shape_base, shift) else {
                continue;
            };
            let normalized = normalize(shape_z.into_storage(), (params.min_area)(z));
            for shape in &normalized {
                let Some(bb) = shape_bbox(shape) else {
                    continue;
                };
                let (tx_min, tx_max, ty_min, ty_max) = tile_cover(bb, z, z, 0);
                for ty in ty_min..=ty_max {
                    for tx in tx_min..=tx_max {
                        let clipped = intersect_rect(shape, buffered_tile_rect(tx, ty), Area::ZERO);
                        for tile_shape in clipped {
                            if is_full_zoom_tile_shape(&tile_shape, tx, ty) {
                                emit_full_tile(
                                    tx,
                                    ty,
                                    &mut scratch,
                                    &mut |out_tx, out_ty, geom| {
                                        out.entry((z, out_tx, out_ty))
                                            .or_insert_with(Vec::new)
                                            .extend_from_slice(geom);
                                    },
                                );
                            } else {
                                encode_tile_shape(
                                    &tile_shape,
                                    tx,
                                    ty,
                                    &mut scratch,
                                    &mut |out_tx, out_ty, geom| {
                                        out.entry((z, out_tx, out_ty))
                                            .or_insert_with(Vec::new)
                                            .extend_from_slice(geom);
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn is_full_zoom_tile_shape(shape: &Shape, tx: u32, ty: u32) -> bool {
        if shape.len() != 1 || shape[0].len() != 4 {
            return false;
        }
        let rect = buffered_tile_rect(tx, ty);
        let corners = [
            p(rect.min_x, rect.min_y),
            p(rect.max_x, rect.min_y),
            p(rect.max_x, rect.max_y),
            p(rect.min_x, rect.max_y),
        ];
        shape[0].iter().all(|point| corners.contains(point))
    }

    fn decoded_cycles(bufs: &[Vec<u32>]) -> Vec<Vec<(i32, i32)>> {
        let mut out = Vec::new();
        for b in bufs {
            for ring in polygon_rings(b) {
                let mut v = ring;
                v.pop();
                let n = v.len();
                let m = (0..n).min_by_key(|&i| v[i]).unwrap_or(0);
                let mut rot: Vec<(i32, i32)> = (0..n).map(|i| v[(m + i) % n]).collect();
                let mut rev = rot.clone();
                rev.reverse();
                let n = rev.len();
                let m = (0..n).min_by_key(|&i| rev[i]).unwrap_or(0);
                let rev: Vec<(i32, i32)> = (0..n).map(|i| rev[(m + i) % n]).collect();
                if rev < rot {
                    rot = rev;
                }
                out.push(rot);
            }
        }
        out.sort();
        out
    }

    #[test]
    fn convexity_early_out_vs_normalize_equivalence() {
        let quads = [
            shape(&[(100, 100), (900, 140), (870, 800), (120, 760)], &[]),
            shape(&[(40, 300), (500, 60), (980, 360), (680, 900)], &[]),
            shape(&[(200, 100), (850, 100), (980, 700), (260, 920)], &[]),
            shape(&[(80, 80), (960, 180), (820, 960), (140, 840)], &[]),
        ];
        let mut scratch = IntEmitScratch::new();
        for quad in quads {
            let draft = Polygon::from_legacy(quad).expect("quad fixture outer");
            let ConvexAdmission::Encode(encodable) = admit_convex(&draft, Area::ZERO) else {
                panic!("convex fixture must take the encoder bypass");
            };
            let mut fast = Vec::new();
            encode_typed_shape(encodable, 0, 0, &mut scratch, &mut |_, _, geom| {
                fast.push(geom.to_vec());
            });

            let mut normalized = Vec::new();
            normalize_into(&mut scratch, draft, Area::ZERO, &mut normalized);
            let mut normal = Vec::new();
            for shape in &normalized {
                encode_typed_shape(
                    Encodable::normalized(shape),
                    0,
                    0,
                    &mut scratch,
                    &mut |_, _, geom| {
                        normal.push(geom.to_vec());
                    },
                );
            }
            assert_eq!(decoded_cycles(&fast), decoded_cycles(&normal));
        }
    }

    #[test]
    fn cut_identity_dp_tol_0_geometry_equivalence_reference() {
        // Landing 1 asserted byte identity against the boolean reference;
        // the Landing 3 splitter keeps the same geometry but not the same
        // bytes (snap-rounded crossings, retained collinear cut-line
        // vertices, verbatim identity-tier clones). The cut identity is
        // therefore pinned as per-tile geometric equivalence: same tile
        // set, XOR-empty decoded geometry per tile.
        let outer = [(900, 900), (13500, 900), (13500, 13200), (900, 13200)];
        let inner = [(5200, 5200), (5200, 7200), (7200, 7200), (7200, 5200)];
        let shape = shape(&outer, &[&inner]);
        let params = params::<0>(2, 0, 2);
        let got = collect_pyramid(&shape, &params);
        let expected = collect_direct(&shape, &params);
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>(),
            "tile sets differ"
        );
        let mut scratch = IntEmitScratch::new();
        for (key, got_geom) in &got {
            let window = IntRect {
                min_x: i32::MIN / 4,
                min_y: i32::MIN / 4,
                max_x: i32::MAX / 4,
                max_y: i32::MAX / 4,
            };
            let one_got: BTreeMap<(u8, u32, u32), Vec<u32>> =
                BTreeMap::from([(*key, got_geom.clone())]);
            let one_exp: BTreeMap<(u8, u32, u32), Vec<u32>> =
                BTreeMap::from([(*key, expected[key].clone())]);
            let got_shapes = commands_to_window_shapes(&one_got, window, &mut scratch);
            let exp_shapes = commands_to_window_shapes(&one_exp, window, &mut scratch);
            assert!(
                xor_shapes_empty(&got_shapes, &exp_shapes),
                "geometry diverges at {key:?}"
            );
        }
    }

    #[test]
    fn full_subtree_shortcut_emits_full_tile_record_set() {
        let params = params::<0>(2, 0, 2);
        let rect = buffered_cell_rect_base(2, PyramidCell { z: 0, tx: 0, ty: 0 });
        let full: Shape = vec![vec![
            p(rect.min_x, rect.min_y),
            p(rect.max_x, rect.min_y),
            p(rect.max_x, rect.max_y),
            p(rect.min_x, rect.max_y),
        ]];

        let got = collect_pyramid(&full, &params);
        let mut expected = BTreeMap::new();
        let mut scratch = IntEmitScratch::new();
        for z in 0..=2 {
            let scale = 1_u32 << u32::from(z);
            for ty in 0..scale {
                for tx in 0..scale {
                    emit_full_tile(tx, ty, &mut scratch, &mut |out_tx, out_ty, geom| {
                        expected.insert((z, out_tx, out_ty), geom.to_vec());
                    });
                }
            }
        }
        assert_eq!(got, expected);
    }

    #[test]
    fn seam_window_dp_tol_16_xor_empty_for_shared_window() {
        let params = params::<16>(1, 1, 1);
        let source = shape(
            &[
                (3300, 600),
                (4850, 3500),
                (4620, 3650),
                (4230, 2450),
                (4090, 2520),
                (3970, 2380),
                (3650, 800),
            ],
            &[],
        );
        let mut int = IntEmitScratch::new();
        let left_frag = intersect_rect(
            &source,
            buffered_cell_rect_base(1, PyramidCell { z: 1, tx: 0, ty: 0 }),
            Area::ZERO,
        );
        let right_frag = intersect_rect(
            &source,
            buffered_cell_rect_base(1, PyramidCell { z: 1, tx: 1, ty: 0 }),
            Area::ZERO,
        );

        let mut left = BTreeMap::new();
        let mut right = BTreeMap::new();
        let mut ps = PyramidScratch::new();
        emit_shape_pyramid_cell(
            frontier_fixture(PyramidCell { z: 1, tx: 0, ty: 0 }, left_frag),
            &params,
            &mut ps,
            &mut |PyramidCell { z, tx, ty }, geom, _kind| {
                left.insert((z, tx, ty), geom.to_vec());
            },
        )
        .result
        .expect("emission succeeds");
        emit_shape_pyramid_cell(
            frontier_fixture(PyramidCell { z: 1, tx: 1, ty: 0 }, right_frag),
            &params,
            &mut ps,
            &mut |PyramidCell { z, tx, ty }, geom, _kind| {
                right.insert((z, tx, ty), geom.to_vec());
            },
        )
        .result
        .expect("emission succeeds");

        let window = IntRect {
            min_x: 4096 - 128,
            min_y: -128,
            max_x: 4096 + 128,
            max_y: 4096 + 128,
        };
        let left_shapes = commands_to_window_shapes(&left, window, &mut int);
        let right_shapes = commands_to_window_shapes(&right, window, &mut int);
        // Window thinning bounds cross-side seam drift to the 2-unit strip
        // tolerance instead of zero: budget the XOR at 2 units times the
        // window height per side.
        let budget = 2 * 2 * u128::try_from(window.max_y - window.min_y).expect("window height");
        let xor_area = xor_shapes_area(&left_shapes, &right_shapes);
        assert!(
            xor_area <= budget,
            "seam window drift {xor_area} exceeds budget {budget}"
        );
    }

    #[test]
    fn seam_window_vw_xor_empty_for_shared_window() {
        // Clone of the DP seam test with the Visvalingam simplifier: the
        // edge-window pins are never removed under either simplifier, so the
        // shared seam vertices are identical on both sides and the tol-2
        // window thinning applies equally. Cross-side drift stays inside the
        // same 2-unit-per-side budget.
        let mut params = params::<16>(1, 1, 1);
        params.simplifier = Simplifier::Visvalingam;
        let source = shape(
            &[
                (3300, 600),
                (4850, 3500),
                (4620, 3650),
                (4230, 2450),
                (4090, 2520),
                (3970, 2380),
                (3650, 800),
            ],
            &[],
        );
        let mut int = IntEmitScratch::new();
        let left_frag = intersect_rect(
            &source,
            buffered_cell_rect_base(1, PyramidCell { z: 1, tx: 0, ty: 0 }),
            Area::ZERO,
        );
        let right_frag = intersect_rect(
            &source,
            buffered_cell_rect_base(1, PyramidCell { z: 1, tx: 1, ty: 0 }),
            Area::ZERO,
        );

        let mut left = BTreeMap::new();
        let mut right = BTreeMap::new();
        let mut ps = PyramidScratch::new();
        emit_shape_pyramid_cell(
            frontier_fixture(PyramidCell { z: 1, tx: 0, ty: 0 }, left_frag),
            &params,
            &mut ps,
            &mut |PyramidCell { z, tx, ty }, geom, _kind| {
                left.insert((z, tx, ty), geom.to_vec());
            },
        )
        .result
        .expect("emission succeeds");
        emit_shape_pyramid_cell(
            frontier_fixture(PyramidCell { z: 1, tx: 1, ty: 0 }, right_frag),
            &params,
            &mut ps,
            &mut |PyramidCell { z, tx, ty }, geom, _kind| {
                right.insert((z, tx, ty), geom.to_vec());
            },
        )
        .result
        .expect("emission succeeds");

        let window = IntRect {
            min_x: 4096 - 128,
            min_y: -128,
            max_x: 4096 + 128,
            max_y: 4096 + 128,
        };
        let left_shapes = commands_to_window_shapes(&left, window, &mut int);
        let right_shapes = commands_to_window_shapes(&right, window, &mut int);
        let budget = 2 * 2 * u128::try_from(window.max_y - window.min_y).expect("window height");
        let xor_area = xor_shapes_area(&left_shapes, &right_shapes);
        assert!(
            xor_area <= budget,
            "seam window drift {xor_area} exceeds budget {budget}"
        );
    }

    /// One tile-sized outer with `holes` square holes on a grid, normalized
    /// exactly as emission would hand it to the ring cap. Confined to tile
    /// (0, 0) at the test zoom per the single-tile test convention.
    fn holed_tile_shape(holes: usize) -> Polygon<Normalized> {
        let outer = [(0, 0), (4096, 0), (4096, 4096), (0, 4096)];
        let mut rings: Vec<Vec<(i32, i32)>> = Vec::with_capacity(holes);
        for k in 0..holes {
            let col = i32::try_from(k % 25).expect("column fits i32");
            let row = i32::try_from(k / 25).expect("row fits i32");
            let x = 100 + col * 160;
            let y = 100 + row * 160;
            rings.push(vec![(x, y), (x, y + 40), (x + 40, y + 40), (x + 40, y)]);
        }
        let refs: Vec<&[(i32, i32)]> = rings.iter().map(Vec::as_slice).collect();
        let raw = shape(&outer, &refs);

        let mut int = IntEmitScratch::new();
        let mut normalized = Vec::new();
        super::super::boolean::normalize_legacy_into(&mut int, raw, Area::ZERO, &mut normalized);
        assert_eq!(normalized.len(), 1, "fixture must normalize to one shape");
        assert_eq!(
            normalized[0].ring_count(),
            holes + 1,
            "fixture must keep every hole"
        );
        normalized.remove(0)
    }

    /// Pieces, plus whether the shape was partitioned (more than one piece).
    fn cap_pieces(input: Polygon<Normalized>, rect: IntRect) -> (Vec<Polygon<Normalized>>, bool) {
        let mut scratch = PyramidScratch::new();
        let mut normalized = vec![input];
        let mut out = Vec::new();
        enforce_ring_cap(
            &mut scratch,
            &mut normalized,
            rect,
            &mut out,
            &mut PyramidStats::default(),
        )
        .expect("a tile rect always splits");
        let partitioned = out.len() > 1;
        (out, partitioned)
    }

    #[test]
    fn ring_cap_indivisible_rect_is_a_typed_error() {
        // The state is unreachable from emission (see the proof at
        // partition_shape_to_ring_cap), so it is constructed directly: an
        // over-cap shape handed a rect with no room to split must fail with
        // its evidence, never emit the over-cap shape or drop it.
        let over_cap = holed_tile_shape(MAX_FEATURE_RINGS);
        let contours = over_cap.ring_count();
        let rect = IntRect {
            min_x: 7,
            min_y: 9,
            max_x: 8,
            max_y: 10,
        };
        let mut scratch = PyramidScratch::new();
        let mut out = Vec::new();
        let err = partition_shape_to_ring_cap(&mut scratch, over_cap, rect, &mut out)
            .expect_err("an indivisible rect must refuse");
        assert_eq!(err, RingCapError { rect, contours });
        assert!(
            out.is_empty(),
            "nothing may be emitted for the failing piece"
        );
    }

    #[test]
    fn ring_cap_error_recycles_pending_shapes() {
        let mut scratch = PyramidScratch::new();
        let pending = holed_tile_shape(0);
        let shape_storage = pending.encoding_rings().as_ptr();
        let contour_storage = pending.outer().as_ptr();
        let mut normalized = vec![holed_tile_shape(MAX_FEATURE_RINGS), pending];
        let rect = IntRect {
            min_x: 7,
            min_y: 9,
            max_x: 8,
            max_y: 10,
        };
        let mut out = Vec::new();
        let mut stats = PyramidStats::default();

        enforce_ring_cap(&mut scratch, &mut normalized, rect, &mut out, &mut stats)
            .expect_err("an indivisible rect must refuse");

        assert_eq!(stats, PyramidStats::default());
        assert!(normalized.is_empty());
        assert!(out.is_empty());
        let recycled = scratch.int.take_shape(1);
        assert_eq!(recycled.as_ptr(), shape_storage);
        assert_eq!(recycled[0].as_ptr(), contour_storage);
        scratch.int.overlay.contour_pool().recycle(recycled);
    }

    #[test]
    fn ring_cap_partition_bounds_every_piece() {
        let original = holed_tile_shape(600);
        let (pieces, partitioned) = cap_pieces(original.clone(), buffered_tile_rect(0, 0));
        assert!(partitioned, "601-contour shape must partition");
        assert!(pieces.len() >= 2, "partition must produce several pieces");
        for piece in &pieces {
            assert!(
                piece.ring_count() <= MAX_FEATURE_RINGS,
                "piece carries {} contours, over the {MAX_FEATURE_RINGS} cap",
                piece.ring_count()
            );
        }
    }

    #[test]
    fn ring_cap_partition_preserves_coverage() {
        // The referee is the i_overlay dev-dependency, not the in-tree engine
        // doing the partition: a fix that DELETED holes instead of splitting
        // the shape would clear the ring census just as well, and only an
        // independent XOR can tell the two apart.
        let original = holed_tile_shape(600);
        let (pieces, _) = cap_pieces(original.clone(), buffered_tile_rect(0, 0));
        let whole: Shapes = vec![original.into_storage()];
        let pieces: Shapes = pieces.into_iter().map(Polygon::into_storage).collect();
        assert_eq!(
            xor_shapes_area(&pieces, &whole),
            0,
            "partition changed the covered area"
        );
    }

    #[test]
    fn ring_cap_leaves_a_shape_at_the_cap_alone() {
        let at_cap = holed_tile_shape(MAX_FEATURE_RINGS - 1);
        assert_eq!(at_cap.ring_count(), MAX_FEATURE_RINGS);
        let (pieces, partitioned) = cap_pieces(at_cap.clone(), buffered_tile_rect(0, 0));
        assert!(!partitioned, "a shape exactly at the cap must not split");
        assert_eq!(pieces, vec![at_cap], "shape must pass through verbatim");
    }

    #[test]
    fn ring_cap_partition_is_deterministic() {
        let original = holed_tile_shape(600);
        let (first, _) = cap_pieces(original.clone(), buffered_tile_rect(0, 0));
        let (second, _) = cap_pieces(original, buffered_tile_rect(0, 0));
        assert_eq!(first, second, "piece stream differs between runs");
    }

    #[test]
    fn ring_cap_stats_match_whole_and_split_traversals() {
        let source = holed_tile_shape(600);
        let params = params::<0>(1, 0, 1);
        let mut scratch = PyramidScratch::new();
        let mut sink = |_, _: &[u32], _| {};
        let whole = emit_shape_pyramid(&source, &params, &mut scratch, &mut sink);
        whole.result.expect("whole pyramid emission succeeds");
        assert_eq!(
            whole.stats,
            PyramidStats {
                ring_cap_partitions: 2,
                ring_cap_pieces: 4,
            }
        );

        let frontier = split_for_parallel(&source, &params, 2, &mut scratch, &mut sink);
        let mut combined = frontier.stats;
        assert_eq!(combined.ring_cap_partitions, 1, "the root partitions");
        for item in frontier.result.expect("frontier preparation succeeds") {
            let worker = emit_shape_pyramid_cell(item, &params, &mut scratch, &mut sink);
            worker.result.expect("frontier emission succeeds");
            combined.ring_cap_partitions += worker.stats.ring_cap_partitions;
            combined.ring_cap_pieces += worker.stats.ring_cap_pieces;
        }
        assert_eq!(combined, whole.stats);
    }

    #[test]
    fn empty_pruning_emits_nothing() {
        let params = params::<0>(2, 0, 2);
        let got = collect_pyramid(&Vec::new(), &params);
        assert!(got.is_empty());
    }

    #[test]
    fn parallel_frontier_can_return_fragments_to_another_scratch() {
        let source = shape(&[(600, 600), (1200, 600), (1200, 1200), (600, 1200)], &[]);
        let params = params::<0>(1, 0, 1);
        let mut emitted = BTreeMap::new();
        let mut sink = |cell: PyramidCell, geom: &[u32], _| {
            emitted.insert((cell.z, cell.tx, cell.ty), geom.to_vec());
        };
        let mut prep_scratch = PyramidScratch::new();
        let frontier = split_for_parallel(&source, &params, 2, &mut prep_scratch, &mut sink)
            .result
            .expect("frontier preparation succeeds");
        assert_eq!(frontier.len(), 1);

        let mut worker_scratch = PyramidScratch::new();
        for item in frontier {
            emit_shape_pyramid_cell(item, &params, &mut worker_scratch, &mut sink)
                .result
                .expect("frontier emission succeeds");
        }
        assert!(!worker_scratch.batch_pool.is_empty());
        assert_eq!(emitted, collect_pyramid(&source, &params));
    }

    #[test]
    fn singleton_world_edge_root_clips_before_emission() {
        let source = shape(&[(-600, 500), (700, 500), (700, 1400), (-600, 1400)], &[]);
        let emitted = collect_pyramid(&source, &params::<0>(2, 1, 1));
        assert_eq!(emitted.len(), 1);
        let rings = polygon_rings(&emitted[&(1, 0, 0)]);
        assert_eq!(rings.len(), 1);
        assert_eq!(
            shape_bbox(&vec![decoded_contour(&rings[0])]),
            Some(IntRect {
                min_x: -128,
                min_y: 250,
                max_x: 350,
                max_y: 700,
            }),
        );
    }

    #[test]
    fn contained_singleton_root_preserves_fragment_and_root_selection() {
        // The next root's buffer reaches the polygon, but its tile does not.
        let source = shape(&[(7800, 500), (8100, 500), (8100, 1400), (7800, 1400)], &[]);
        let mut scratch = PyramidScratch::new();
        let roots = root_fragments(&source, &params::<0>(2, 1, 1), &mut scratch);
        assert_eq!(
            roots,
            vec![(
                PyramidCell { z: 1, tx: 0, ty: 0 },
                into_fragments(
                    normalize(source, Area::ZERO)
                        .into_iter()
                        .map(Polygon::from_cleaned)
                        .collect()
                ),
            )],
        );
        for (_, frag) in roots {
            scratch.return_batch(frag);
        }
        #[cfg(debug_assertions)]
        scratch.finish_fragments(0);
    }

    #[test]
    fn world_edge_cell_rects_extend_and_clamp_edge_cells() {
        let rect = buffered_cell_rect_base(2, PyramidCell { z: 1, tx: 0, ty: 0 });
        assert!(rect.min_x < 0);
        assert!(rect.min_y < 0);
        let max_rect = buffered_cell_rect_base(2, PyramidCell { z: 1, tx: 1, ty: 1 });
        assert!(max_rect.max_x > 1_i32 << 14);
        assert!(max_rect.max_y > 1_i32 << 14);

        let source = shape(&[(-80, 500), (700, 500), (700, 1400), (-80, 1400)], &[]);
        let params = params::<0>(2, 1, 1);
        let got = collect_pyramid(&source, &params);
        assert!(!got.is_empty());
        assert!(got.keys().all(|&(_, tx, ty)| tx == 0 && ty == 0));
    }

    fn commands_to_window_shapes(
        records: &BTreeMap<(u8, u32, u32), Vec<u32>>,
        window: IntRect,
        scratch: &mut IntEmitScratch,
    ) -> Shapes {
        let mut out = Vec::new();
        for (&(_z, tx, ty), geom) in records {
            let ox = tile_origin(tx);
            let oy = tile_origin(ty);
            let rings = polygon_rings(geom);
            if rings.is_empty() {
                continue;
            }
            let mut tile_shape = Vec::with_capacity(rings.len());
            for ring in rings {
                let mut contour: Contour =
                    ring.into_iter().map(|(x, y)| p(x + ox, y + oy)).collect();
                if contour.first() == contour.last() {
                    contour.pop();
                }
                tile_shape.push(contour);
            }
            for normalized in normalize(tile_shape, Area::ZERO) {
                let mut clipped = Vec::new();
                intersect_rect_into(scratch, &normalized, window, Area::ZERO, &mut clipped);
                out.extend(clipped.into_iter().map(Polygon::into_storage));
            }
        }
        out
    }

    /// Set equality up to degenerate boundary artifacts: two equivalent
    /// decompositions with coincident edges can XOR to zero-AREA residue
    /// rings, which is_empty() would miscount as divergence.
    fn xor_shapes_empty(a: &Shapes, b: &Shapes) -> bool {
        xor_shapes_area(a, b) == 0
    }
}
