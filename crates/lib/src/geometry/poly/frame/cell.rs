//! Per-cell rescaling, simplification, ring partitioning and localization.
//! Zoom-space geometry never leaves this module.

use super::grid::{Cell, Grid};
use super::{Base, Space, SpaceTag, sealed};
use crate::geometry::poly::boolean::{intersect_rect_into, normalize_into};
use crate::geometry::poly::polygon::{
    ContourPool, Draft, Fragment, Normalized, PinSet, Pinned, PinnedPolygonBuilder, PinnedRef,
    PinnedRings, Polygon, Rect, RingRole,
};
use crate::geometry::poly::pyramid::{
    PyramidEmitKind, PyramidParams, PyramidScratch, PyramidSink, PyramidStats, Simplifier, TileAddr,
};
use crate::geometry::poly::ring::{
    PinnedRingMut, contour_area_is_below, is_convex_ring, ring_is_valid,
};
use crate::geometry::poly::simplify::{
    DpScratch, simplify_pinned_dp, simplify_pinned_vw, vw_area_threshold,
};
use crate::geometry::poly::space::{TILE_BUFFER_I32, TILE_EXTENT_I32, shift_round, split_rect};
use crate::geometry::poly::{Contour, IntEmitScratch, IntPoint};
use crate::geometry::polygon::{self, Area, Area2x, WINDOW_DP_TOL};
use crate::mvt;
use crate::tile_model::consumer_limits::MAX_FEATURE_RINGS;
use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Zoom;
impl sealed::Sealed for Zoom {}
impl SpaceTag for Zoom {}

#[derive(Clone, Copy)]
struct Frame<const G: u8> {
    grid: Grid<G>,
    cell: Cell<G>,
    shift: u8,
    origin: (i32, i32),
}

impl<const G: u8> Frame<G> {
    fn new(grid: Grid<G>, cell: Cell<G>) -> Self {
        let origin = |t| i32::try_from(t).expect("validated cell index fits i32") * TILE_EXTENT_I32;
        Self {
            grid,
            cell,
            shift: grid.shift(cell.z()),
            origin: (origin(cell.tx()), origin(cell.ty())),
        }
    }

    fn buffered_rect(self) -> Rect<Zoom> {
        let (x, y) = self.origin;
        Rect::new(
            Space::new(),
            x - TILE_BUFFER_I32,
            y - TILE_BUFFER_I32,
            x + TILE_EXTENT_I32 + TILE_BUFFER_I32,
            y + TILE_EXTENT_I32 + TILE_BUFFER_I32,
        )
    }
}

#[derive(Default)]
pub(in crate::geometry::poly) struct CellScratch {
    edge_flags: PinnedRings,
    flags_z: PinnedRings,
    source_pins_z: PinSet<Zoom>,
    batches: Vec<Vec<Polygon<Zoom, Normalized>>>,
}

impl CellScratch {
    fn take_batch(&mut self) -> Vec<Polygon<Zoom, Normalized>> {
        self.batches.pop().unwrap_or_default()
    }

    fn return_batch(
        &mut self,
        int: &mut IntEmitScratch,
        mut batch: Vec<Polygon<Zoom, Normalized>>,
    ) {
        int.recycle_batch(&mut batch);
        self.batches.push(batch);
    }

    fn collect_source_pins_z<const G: u8>(
        &mut self,
        int: &mut IntEmitScratch,
        frame: Frame<G>,
        shape: &Polygon<Base<G>, Fragment>,
        pins: &PinSet<Base<G>>,
    ) {
        self.source_pins_z.clear();
        if frame.shift == 0 {
            self.source_pins_z.points.extend(
                shape
                    .rings()
                    .flat_map(|(_, ring)| ring)
                    .copied()
                    .filter(|&point| pins.contains(point))
                    .map(|point| (point.x, point.y)),
            );
            return;
        }

        // The first pass has finished with these masks. Project only the
        // source flags through the same rounding and vertex cleanup.
        let mut has_source_pin = false;
        let source = self.edge_flags.fill_for(shape, |_, ring, flags| {
            flags.extend(ring.iter().map(|p| {
                let pinned = pins.contains(*p);
                has_source_pin |= pinned;
                pinned
            }));
        });
        if !has_source_pin {
            return;
        }
        if let Some(projected) = rescale(
            frame,
            &source,
            int.overlay.contour_pool(),
            &mut self.flags_z,
        ) {
            self.source_pins_z.extend_from_pinned(&projected);
            int.recycle_polygon(projected.unpin());
        }
    }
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
    /// The indivisible clip rect, in the cell's global zoom-z coordinates.
    /// Diagnostic data only: zoom space has no type outside this module, so
    /// the rect leaves it as bare numbers.
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
    /// Contours the piece carried, over [`MAX_FEATURE_RINGS`].
    pub contours: usize,
}

impl std::fmt::Display for RingCapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ring-cap partition reached an indivisible rect ({}, {})-({}, {}) with {} contours, \
             over the {MAX_FEATURE_RINGS}-ring cap",
            self.min_x, self.min_y, self.max_x, self.max_y, self.contours
        )
    }
}

impl std::error::Error for RingCapError {}

/// Rescale one descent fragment into a zoom-space draft, the per-cell entry.
/// Shift zero copies points and masks verbatim, unfiltered, so a zero-area
/// ring survives exactly as it arrived. A positive shift rounds, drops
/// consecutive duplicates, keeps rings passing `ring_is_valid`, orients by
/// role and drops the whole polygon when its outer dies. Storage comes from
/// `pool` and goes back to it through `into_storage` once the cell is done.
fn rescale<'m, const G: u8>(
    frame: Frame<G>,
    src: &PinnedRef<'_, Base<G>, Fragment>,
    pool: &mut ContourPool,
    out_masks: &'m mut PinnedRings,
) -> Option<Pinned<'m, Zoom, Draft>> {
    let shift = frame.shift;
    if shift == 0 {
        return Some(Pinned::copy_raw_pinned(
            Space::new(),
            src.ring_count(),
            src.rings().map(|(_, ring, flags)| (ring, flags)),
            pool,
            out_masks,
        ));
    }
    let mut rings = src.rings();
    let (_, outer, outer_flags) = rings.next()?;
    let fill = |ring: &Contour, flags: &[bool], dst: &mut PinnedRingMut<'_>| {
        for (&point, &pin) in ring.iter().zip(flags) {
            dst.push_nonduplicate(
                IntPoint::new(shift_round(point.x, shift), shift_round(point.y, shift)),
                pin,
            );
        }
        dst.remove_closing_duplicate();
        ring_is_valid(dst.points())
    };
    let mut builder = PinnedPolygonBuilder::new(Space::new(), pool, out_masks, src.ring_count())
        .push_outer(|dst| fill(outer, outer_flags, dst))?;
    for (_, ring, flags) in rings {
        builder.push_hole(|dst| fill(ring, flags, dst));
    }
    Some(builder.finish())
}

/// Emit one validated cell's base fragments as tile-local command words.
/// The single entry into zoom space: every zoom-space value is built,
/// used and recycled inside this call, and only encoded words reach `sink`.
pub(in crate::geometry::poly) fn emit_cell<const G: u8>(
    cell: Cell<G>,
    frag: &[Polygon<Base<G>, Fragment>],
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError> {
    let frame = Frame::new(params.grid, cell);
    let PyramidScratch {
        int,
        cell_scratch: scratch,
        ..
    } = scratch;
    let dp_tol = (params.dp_tol)(cell.z());
    let min_area = (params.min_area)(cell.z());
    for shape in frag {
        let edges = build_edge_flags(shape, params, frame, &mut scratch.edge_flags);
        let pool = int.overlay.contour_pool();
        let Some(pinned) = rescale(frame, &edges, pool, &mut scratch.flags_z) else {
            continue;
        };
        let simplified = match params.simplifier {
            Simplifier::DouglasPeucker => simplify_pinned_dp(pinned, dp_tol, pool, &mut int.dp),
            Simplifier::Visvalingam => {
                simplify_pinned_vw(pinned, vw_area_threshold(dp_tol), pool, &mut int.vw)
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
                scratch.collect_source_pins_z(int, frame, shape, pins);
                (!scratch.source_pins_z.is_empty()).then_some(&scratch.source_pins_z)
            } else {
                None
            };
            let Some(thinned) = thin_window_runs(
                shape_z,
                frame.origin,
                source_pins_z,
                &mut scratch.edge_flags,
                int.overlay.contour_pool(),
                &mut int.dp,
            ) else {
                continue;
            };
            shape_z = thinned;
        }

        if dp_tol.get() > 0 {
            match admit_convex(&shape_z, min_area) {
                ConvexAdmission::Encode(encodable) => {
                    localize(encodable, frame.origin, int);
                    emit_fragment(sink, frame.cell, &int.geom_buf);
                    int.recycle_polygon(shape_z);
                    continue;
                }
                ConvexAdmission::Discard => {
                    int.recycle_polygon(shape_z);
                    continue;
                }
                ConvexAdmission::Normalize => {}
            }
        }

        let mut normalized = scratch.take_batch();
        normalize_into(int, shape_z, min_area, &mut normalized);
        let result = emit_normalized(int, frame, &mut normalized, scratch, sink, stats);
        scratch.return_batch(int, normalized);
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
fn emit_normalized<const G: u8>(
    int: &mut IntEmitScratch,
    frame: Frame<G>,
    normalized: &mut Vec<Polygon<Zoom, Normalized>>,
    scratch: &mut CellScratch,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError> {
    let encode =
        |int: &mut IntEmitScratch, shapes: &[Polygon<Zoom, Normalized>], sink: PyramidSink<'_>| {
            for tile_shape in shapes {
                localize(Encodable::normalized(tile_shape), frame.origin, int);
                emit_fragment(sink, frame.cell, &int.geom_buf);
            }
        };
    if !normalized
        .iter()
        .any(|s| s.ring_count() > MAX_FEATURE_RINGS)
    {
        encode(int, normalized, sink);
        return Ok(());
    }
    let mut capped = scratch.take_batch();
    let result = enforce_ring_cap(
        int,
        scratch,
        normalized,
        frame.buffered_rect(),
        &mut capped,
        stats,
    );
    // Nothing of a failing cell is emitted: the run is about to fail.
    if result.is_ok() {
        encode(int, &capped, sink);
    }
    scratch.return_batch(int, capped);
    result
}

fn emit_fragment<const G: u8>(sink: PyramidSink<'_>, cell: Cell<G>, geom: &[u32]) {
    if !geom.is_empty() {
        sink(
            TileAddr {
                z: cell.z(),
                tx: cell.tx(),
                ty: cell.ty(),
            },
            geom,
            PyramidEmitKind::Fragment,
        );
    }
}

/// Move every shape of `normalized` into `out`, partitioning the ones over
/// [`MAX_FEATURE_RINGS`] so no emitted shape exceeds the cap. `rect` is the
/// shapes' clip rect in the same global zoom-z coordinates they are held in.
/// Count each partition and its pieces once the partition succeeds.
fn enforce_ring_cap(
    int: &mut IntEmitScratch,
    scratch: &mut CellScratch,
    normalized: &mut Vec<Polygon<Zoom, Normalized>>,
    rect: Rect<Zoom>,
    out: &mut Vec<Polygon<Zoom, Normalized>>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError> {
    let mut pending = normalized.drain(..);
    let result = pending.try_for_each(|shape| {
        if shape.ring_count() > MAX_FEATURE_RINGS {
            let before = out.len();
            partition_shape_to_ring_cap(int, scratch, shape, rect, out)?;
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
            int.recycle_polygon(shape);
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
    int: &mut IntEmitScratch,
    scratch: &mut CellScratch,
    shape: Polygon<Zoom, Normalized>,
    rect: Rect<Zoom>,
    out: &mut Vec<Polygon<Zoom, Normalized>>,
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
        int.recycle_polygon(shape);
        return Err(RingCapError {
            min_x: rect.min_x(),
            min_y: rect.min_y(),
            max_x: rect.max_x(),
            max_y: rect.max_y(),
            contours,
        });
    };
    let mut result = Ok(());
    for half in [low, high] {
        let mut pieces = scratch.take_batch();
        intersect_rect_into(int, &shape, half, Area::ZERO, &mut pieces);
        let mut pending = pieces.drain(..);
        result = pending.try_for_each(|piece| {
            if piece.ring_count() > MAX_FEATURE_RINGS {
                partition_shape_to_ring_cap(int, scratch, piece, half, out)
            } else {
                out.push(piece);
                Ok(())
            }
        });
        // The drain still owns any pieces left after a recursive error.
        for piece in pending {
            int.recycle_polygon(piece);
        }
        scratch.return_batch(int, pieces);
        if result.is_err() {
            break;
        }
    }
    int.recycle_polygon(shape);
    result
}

/// Second simplification pass over a zoom-scale shape at WINDOW_DP_TOL.
/// Source junctions, supplied in zoom coordinates, and the endpoints of
/// maximal in-window vertex runs stay pinned. The window is the 128-unit
/// buffer of the cell's tile edge lines. Run endpoints include the cut
/// vertices on clip lines, so fragment bounds survive while unpinned run
/// interiors thin to WINDOW_DP_TOL fidelity.
///
/// Window membership uses the rounded coordinates. `build_edge_flags` checks
/// the initial edge strips in base coordinates. With a two-bit downshift, x=513
/// rounds to 128: outside the base strip of width 512, inside this strip.
/// Sharing a post-rescale window would change first-pass pins, not just
/// remove duplicate arithmetic. Preserve this distinction unless changing
/// polygon output and rotating the durable ocean artifact is intended.
fn thin_window_runs(
    shape_z: Polygon<Zoom, Draft>,
    origin: (i32, i32),
    source_pins_z: Option<&PinSet<Zoom>>,
    flags_buf: &mut PinnedRings,
    pool: &mut ContourPool,
    dp: &mut DpScratch,
) -> Option<Polygon<Zoom, Draft>> {
    let left = i64::from(origin.0);
    let right = left + i64::from(TILE_EXTENT_I32);
    let top = i64::from(origin.1);
    let bottom = top + i64::from(TILE_EXTENT_I32);
    let buffer = i64::from(TILE_BUFFER_I32);

    let mut any_window = false;
    let pinned = Pinned::fill(shape_z, flags_buf, |_, ring, flags| {
        let n = ring.len();
        let in_window = |p: IntPoint| {
            near_line(i64::from(p.x), left, buffer)
                || near_line(i64::from(p.x), right, buffer)
                || near_line(i64::from(p.y), top, buffer)
                || near_line(i64::from(p.y), bottom, buffer)
        };
        if let Some(pins) = source_pins_z {
            flags.extend(ring.iter().map(|p| pins.contains(*p)));
        } else {
            flags.resize(n, false);
        }
        for i in 0..n {
            if !in_window(ring[i]) {
                continue;
            }
            any_window = true;
            let prev = ring[if i == 0 { n - 1 } else { i - 1 }];
            let next = ring[if i + 1 < n { i + 1 } else { 0 }];
            if !in_window(prev) || !in_window(next) {
                flags[i] = true;
            }
        }
    });
    if any_window {
        simplify_pinned_dp(pinned, WINDOW_DP_TOL, pool, dp).map(Pinned::unpin)
    } else {
        Some(pinned.unpin())
    }
}

// Classify before rescale, retaining source junctions and segment crossings.
// Do not replace this with the rounded window in `thin_window_runs`: at
// maxz=2, z=0, tx=ty=0, (513, 8192) is outside every base edge strip but
// rounds to (128, 2048), inside the left zoom-space strip. Both points fit
// within that one tile. Rescale carries these flags forward (OR-ing flags
// on collapsed vertices); rounding must not silently introduce new pins.
fn build_edge_flags<'a, const G: u8>(
    shape: &'a Polygon<Base<G>, Fragment>,
    params: &PyramidParams<'_, G>,
    frame: Frame<G>,
    out: &'a mut PinnedRings,
) -> PinnedRef<'a, Base<G>, Fragment> {
    let cell = frame.cell;
    let tile_size = frame.grid.tile_size(cell.z());
    let buffer = i64::from(TILE_BUFFER_I32) << frame.shift;
    let left = i64::from(cell.tx()) * tile_size;
    let right = i64::from(cell.tx() + 1) * tile_size;
    let top = i64::from(cell.ty()) * tile_size;
    let bottom = i64::from(cell.ty() + 1) * tile_size;
    out.fill_for(shape, |_, ring, flags| {
        for p in ring {
            let junction = params.pins.is_some_and(|pins| pins.contains(*p));
            let edge_window = near_line(i64::from(p.x), left, buffer)
                || near_line(i64::from(p.x), right, buffer)
                || near_line(i64::from(p.y), top, buffer)
                || near_line(i64::from(p.y), bottom, buffer);
            flags.push(junction || edge_window);
        }
        if ring.len() >= 2 {
            for i in 0..ring.len() {
                let j = if i + 1 < ring.len() { i + 1 } else { 0 };
                if segment_crosses_line(i64::from(ring[i].x), i64::from(ring[j].x), left)
                    || segment_crosses_line(i64::from(ring[i].x), i64::from(ring[j].x), right)
                    || segment_crosses_line(i64::from(ring[i].y), i64::from(ring[j].y), top)
                    || segment_crosses_line(i64::from(ring[i].y), i64::from(ring[j].y), bottom)
                {
                    flags[i] = true;
                    flags[j] = true;
                }
            }
        }
    })
}

fn near_line(v: i64, line: i64, buffer: i64) -> bool {
    (v - line).abs() <= buffer
}

fn segment_crosses_line(a: i64, b: i64, line: i64) -> bool {
    a.min(b) <= line && a.max(b) >= line && a != b
}

#[derive(Clone, Copy)]
struct Encodable<'a>(&'a [Contour]);

impl<'a> Encodable<'a> {
    fn normalized(polygon: &'a Polygon<Zoom, Normalized>) -> Self {
        debug_assert!(polygon.ring_count() <= MAX_FEATURE_RINGS);
        Self(polygon.encoding_rings())
    }
}

enum ConvexAdmission<'a> {
    Encode(Encodable<'a>),
    Discard,
    Normalize,
}

fn admit_convex(polygon: &Polygon<Zoom, Draft>, min_area: Area) -> ConvexAdmission<'_> {
    if !polygon.holes().is_empty() || !is_convex_ring(polygon.outer()) {
        ConvexAdmission::Normalize
    } else if contour_area_is_below(polygon.outer(), min_area) {
        ConvexAdmission::Discard
    } else {
        ConvexAdmission::Encode(Encodable(polygon.encoding_rings()))
    }
}

fn localize(tile_shape: Encodable<'_>, (ox, oy): (i32, i32), scratch: &mut IntEmitScratch) {
    scratch.geom_buf.clear();
    scratch.tile_points.clear();
    scratch.tile_ranges.clear();
    let (outer, holes) = tile_shape.0.split_first().expect("encodable outer");
    append_translated_ring(
        outer,
        ox,
        oy,
        RingRole::Outer,
        &mut scratch.tile_points,
        &mut scratch.tile_ranges,
    );
    if scratch.tile_ranges.is_empty() {
        return;
    }
    for hole in holes {
        append_translated_ring(
            hole,
            ox,
            oy,
            RingRole::Hole,
            &mut scratch.tile_points,
            &mut scratch.tile_ranges,
        );
    }

    mvt::encode_polygon_ranges(
        &mut scratch.geom_buf,
        &scratch.tile_points,
        &scratch.tile_ranges,
    );
}

fn append_translated_ring(
    contour: &Contour,
    ox: i32,
    oy: i32,
    role: RingRole,
    points: &mut Vec<(i32, i32)>,
    ranges: &mut Vec<Range<usize>>,
) {
    debug_assert!(contour.len() >= 3);
    // Positive shoelace renders clockwise in y-down tiles.
    let start = points.len();
    points.extend(contour.iter().map(|p| (p.x - ox, p.y - oy)));
    if points[start..].first() != points[start..].last()
        && let Some(&first) = points.get(start)
    {
        points.push(first);
    }
    let expected = role.orientation();
    if polygon::should_reverse(signed_area_tile_2x(&points[start..]), expected) {
        points[start..].reverse();
    }
    if points.len() >= start + 4 {
        ranges.push(start..points.len());
    } else {
        points.truncate(start);
    }
}

fn signed_area_tile_2x(ring: &[(i32, i32)]) -> Area2x {
    polygon::signed_area_2x(ring.iter().copied())
}

#[cfg(test)]
pub(in crate::geometry::poly) fn encode_fixture(
    shape: &crate::geometry::poly::RawPolygonFixture,
    tx: u32,
    ty: u32,
    scratch: &mut IntEmitScratch,
    sink: &mut dyn FnMut(u32, u32, &[u32]),
) {
    let polygon = Polygon::from_cleaned(Space::<Zoom>::new(), shape.clone());
    let origin = |t| i32::try_from(t).expect("fixture index fits") * TILE_EXTENT_I32;
    localize(
        Encodable::normalized(&polygon),
        (origin(tx), origin(ty)),
        scratch,
    );
    if !scratch.geom_buf.is_empty() {
        sink(tx, ty, &scratch.geom_buf);
    }
}

#[cfg(test)]
pub(in crate::geometry::poly) fn holed_fixture(
    holes: usize,
) -> crate::geometry::poly::RawPolygonFixture {
    tests::holed_tile_shape(holes).into_storage()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::poly::test_support::{
        fixture, fragment_fixture, p, shape, xor_shapes_area,
    };
    use crate::geometry::poly::{RawPolygonFixture as Shape, RawPolygonFixtures as Shapes};
    use crate::mvt::decode::polygon_rings;

    fn buffered_tile_rect(tx: u32, ty: u32) -> Rect<Zoom> {
        let grid = Grid::<0>::new();
        Frame::new(grid, grid.cell(0, tx, ty).expect("fixture cell")).buffered_rect()
    }

    #[test]
    fn convex_admission_three_outcomes() {
        let convex = fixture(
            Space::<Zoom>::new(),
            shape(&[(0, 0), (4, 0), (4, 4), (0, 4)], &[]),
        )
        .expect("convex fixture");
        assert!(matches!(
            admit_convex(&convex, Area::from_u64(16)),
            ConvexAdmission::Encode(_)
        ));
        assert!(matches!(
            admit_convex(&convex, Area::from_u64(17)),
            ConvexAdmission::Discard
        ));
        let concave = fixture(
            Space::<Zoom>::new(),
            shape(&[(0, 0), (4, 0), (1, 1), (4, 4), (0, 4)], &[]),
        )
        .expect("concave fixture");
        assert!(matches!(
            admit_convex(&concave, Area::ZERO),
            ConvexAdmission::Normalize
        ));
    }

    #[test]
    fn encoder_outer_failure_emits_nothing() {
        let malformed = Polygon::from_cleaned(
            Space::<Zoom>::new(),
            vec![
                vec![p(0, 0), p(4, 0), p(0, 0)],
                vec![p(1, 1), p(1, 2), p(2, 1)],
            ],
        );
        let mut scratch = IntEmitScratch::new();
        localize(Encodable::normalized(&malformed), (0, 0), &mut scratch);
        assert!(scratch.geom_buf.is_empty());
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
            let draft = fixture(Space::<Zoom>::new(), quad).expect("quad fixture outer");
            let ConvexAdmission::Encode(encodable) = admit_convex(&draft, Area::ZERO) else {
                panic!("convex fixture must take the encoder bypass");
            };
            localize(encodable, (0, 0), &mut scratch);
            let fast = vec![scratch.geom_buf.clone()];

            let mut normalized = Vec::new();
            normalize_into(&mut scratch, draft, Area::ZERO, &mut normalized);
            let mut normal = Vec::new();
            for shape in &normalized {
                localize(Encodable::normalized(shape), (0, 0), &mut scratch);
                normal.push(scratch.geom_buf.clone());
            }
            assert_eq!(decoded_cycles(&fast), decoded_cycles(&normal));
        }
    }

    /// One tile-sized outer with `holes` square holes on a grid, normalized
    /// exactly as emission would hand it to the ring cap. Confined to tile
    /// (0, 0) at the test zoom per the single-tile test convention.
    pub(super) fn holed_tile_shape(holes: usize) -> Polygon<Zoom, Normalized> {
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
        crate::geometry::poly::boolean::normalize_legacy_into(
            Space::new(),
            &mut int,
            raw,
            Area::ZERO,
            &mut normalized,
        );
        assert_eq!(normalized.len(), 1, "fixture must normalize to one shape");
        assert_eq!(
            normalized[0].ring_count(),
            holes + 1,
            "fixture must keep every hole"
        );
        normalized.remove(0)
    }

    /// Pieces, plus whether the shape was partitioned (more than one piece).
    fn cap_pieces(
        input: Polygon<Zoom, Normalized>,
        rect: Rect<Zoom>,
    ) -> (Vec<Polygon<Zoom, Normalized>>, bool) {
        let mut int = IntEmitScratch::new();
        let mut scratch = CellScratch::default();
        let mut normalized = vec![input];
        let mut out = Vec::new();
        enforce_ring_cap(
            &mut int,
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
        let rect = Rect::new(Space::new(), 7, 9, 8, 10);
        let mut int = IntEmitScratch::new();
        let mut scratch = CellScratch::default();
        let mut out = Vec::new();
        let err = partition_shape_to_ring_cap(&mut int, &mut scratch, over_cap, rect, &mut out)
            .expect_err("an indivisible rect must refuse");
        assert_eq!(
            err,
            RingCapError {
                min_x: 7,
                min_y: 9,
                max_x: 8,
                max_y: 10,
                contours
            }
        );
        assert!(
            out.is_empty(),
            "nothing may be emitted for the failing piece"
        );
    }

    #[test]
    fn ring_cap_error_recycles_pending_shapes() {
        let mut int = IntEmitScratch::new();
        let mut scratch = CellScratch::default();
        let pending = holed_tile_shape(0);
        let shape_storage = pending.encoding_rings().as_ptr();
        let contour_storage = pending.outer().as_ptr();
        let mut normalized = vec![holed_tile_shape(MAX_FEATURE_RINGS), pending];
        let rect = Rect::new(Space::new(), 7, 9, 8, 10);
        let mut out = Vec::new();
        let mut stats = PyramidStats::default();

        enforce_ring_cap(
            &mut int,
            &mut scratch,
            &mut normalized,
            rect,
            &mut out,
            &mut stats,
        )
        .expect_err("an indivisible rect must refuse");

        assert_eq!(stats, PyramidStats::default());
        assert!(normalized.is_empty());
        assert!(out.is_empty());
        let recycled = int.take_shape(1);
        assert_eq!(recycled.as_ptr(), shape_storage);
        assert_eq!(recycled[0].as_ptr(), contour_storage);
        int.overlay.contour_pool().recycle(recycled);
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

    const INTERIOR_JUNCTION: IntPoint = IntPoint { x: 512, y: 1023 };

    fn window_thinning_fixture() -> Shape {
        vec![vec![
            p(64, 256),
            p(128, 256), // Collinear window-run endpoint.
            p(1024, 256),
            p(1024, 1024),
            INTERIOR_JUNCTION, // One unit off the edge, outside the window.
            p(64, 1024),
            p(65, 640), // Unpinned detail inside the window run.
        ]]
    }

    fn thin_window_fixture(shape: &Shape, pins: Option<&PinSet<Zoom>>) -> Shape {
        let mut pool = ContourPool::default();
        let shape = fixture(Space::new(), shape.clone()).expect("outer");
        thin_window_runs(
            shape,
            (0, 0),
            pins,
            &mut PinnedRings::default(),
            &mut pool,
            &mut DpScratch::default(),
        )
        .expect("window shape survives")
        .into_storage()
    }

    #[test]
    fn thin_window_runs_keeps_an_interior_source_junction_and_run_endpoints() {
        let shape = window_thinning_fixture();
        let mut pins = PinSet::default();
        pins.points
            .insert((INTERIOR_JUNCTION.x, INTERIOR_JUNCTION.y));

        let shape = thin_window_fixture(&shape, Some(&pins));

        let mut expected = window_thinning_fixture();
        expected[0].truncate(6);
        assert_eq!(shape, expected);
    }

    #[test]
    fn thin_window_runs_without_source_pins_keeps_the_existing_output() {
        let shape = window_thinning_fixture();

        let shape = thin_window_fixture(&shape, None);

        assert_eq!(
            shape,
            vec![vec![
                p(64, 256),
                p(128, 256),
                p(1024, 256),
                p(1024, 1024),
                p(64, 1024),
            ]]
        );
    }

    use crate::geometry::poly::space::rescale_shape;

    #[test]
    fn rescale_shift_zero_copies_verbatim() {
        let grid = Grid::<0>::new();
        let frame = Frame::new(grid, grid.cell(0, 0, 0).expect("fixture cell"));
        let points = vec![p(1, 1), p(3, 3), p(1, 3), p(3, 1)];
        let source = fragment_fixture(grid.space(), vec![points.clone()]);
        let mut input_masks = PinnedRings::default();
        let source = input_masks.fill_for(&source, |_, _, flags| {
            flags.extend([false, true, false, true]);
        });
        let mut output_masks = PinnedRings::default();
        let mut pool = ContourPool::default();
        let copy = rescale(frame, &source, &mut pool, &mut output_masks)
            .expect("zero shift preserves the crossing");
        assert!(copy.pinned_points().eq([points[1], points[3]]));
        assert_eq!(copy.unpin().outer(), &points);
    }

    #[test]
    fn source_pins_are_scoped_to_one_fragment() {
        let grid = Grid::<2>::new();
        let frame = Frame::new(grid, grid.cell(0, 0, 0).expect("fixture cell"));
        let first = vec![vec![p(400, 8192), p(800, 8192), p(800, 8400)]];
        let second = vec![vec![p(401, 8192), p(800, 8400), p(404, 8800)]];
        let mut pins = PinSet::default();
        let mut masks = PinnedRings::default();
        let pinned = Pinned::fill(
            fixture(grid.space(), first.clone()).expect("outer"),
            &mut masks,
            |_, ring, flags| flags.extend(ring.iter().map(|point| *point == p(400, 8192))),
        );
        pins.extend_from_pinned(&pinned);
        let mut scratch = CellScratch::default();
        let mut int = IntEmitScratch::new();
        scratch.collect_source_pins_z(
            &mut int,
            frame,
            &fragment_fixture(grid.space(), first),
            &pins,
        );
        assert!(scratch.source_pins_z.contains(p(100, 2048)));
        scratch.collect_source_pins_z(
            &mut int,
            frame,
            &fragment_fixture(grid.space(), second),
            &pins,
        );
        assert!(!scratch.source_pins_z.contains(p(100, 2048)));
    }

    fn merc_ring(coords: &[(f64, f64)]) -> Vec<crate::geometry::projection::Point> {
        coords
            .iter()
            .map(|&(x, y)| crate::geometry::projection::Point::new(x, y))
            .collect()
    }

    #[test]
    fn rescale_shape_s_zero_identity() {
        let shape = crate::geometry::poly::test_support::square_shape(0, 4096);
        assert_eq!(rescale_shape(&shape, 0).expect("outer remains"), shape);
    }

    #[test]
    fn rescale_shape_s_gt_zero_within_one_of_direct_quantization() {
        let outer = merc_ring(&[(0.12345, 0.10), (0.35, 0.10), (0.35, 0.30), (0.12345, 0.30)]);
        let base = Grid::<4>::new()
            .quantize_ocean(&outer, &[])
            .expect("valid polygon")
            .into_storage();
        let scaled = rescale_shape(&base, 2).expect("outer remains");
        let direct = Grid::<2>::new()
            .quantize_ocean(&outer, &[])
            .expect("valid polygon");
        for (a, b) in scaled[0].iter().zip(direct.outer()) {
            assert!((a.x - b.x).abs() <= 1, "{} vs {}", a.x, b.x);
            assert!((a.y - b.y).abs() <= 1, "{} vs {}", a.y, b.y);
        }
    }

    #[test]
    fn rescale_shape_duplicate_collapse_after_downshift() {
        let shape = vec![vec![p(0, 0), p(1, 0), p(8, 8), p(0, 8)]];
        let scaled = rescale_shape(&shape, 4).expect("outer remains");
        assert_eq!(scaled[0], vec![p(0, 0), p(1, 1), p(0, 1)]);
    }

    #[test]
    fn rescale_drops_holes_when_original_outer_collapses() {
        // A contract fixture: the second ring must never become an outer,
        // regardless of whether the input holes were properly contained.
        let shape = vec![
            vec![p(0, 0), p(1, 0), p(1, 1), p(0, 1)],
            vec![p(4, 4), p(4, 12), p(12, 12), p(12, 4)],
        ];
        assert!(rescale_shape(&shape, 2).is_none());
        let grid = Grid::<2>::new();
        let frame = Frame::new(grid, grid.cell(0, 0, 0).expect("fixture cell"));
        let fragment = fragment_fixture(grid.space(), shape);
        let mut flags = PinnedRings::default();
        let paired = flags.fill_for(&fragment, |role, ring, pins| {
            pins.resize(ring.len(), role == RingRole::Hole);
        });
        let mut out_flags = PinnedRings::default();
        assert!(rescale(frame, &paired, &mut ContourPool::default(), &mut out_flags).is_none());
        assert!(out_flags.is_empty());
    }
}
