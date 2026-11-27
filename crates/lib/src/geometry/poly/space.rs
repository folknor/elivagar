//! Polygon coordinates on the base grid, per-zoom grids and tile-local grid.
//!
//! Base units are MVT extent units at the chosen grid zoom. OSM polygons
//! use the profile's top zoom. Ocean polygons use the top zoom of their
//! pass. Quantization preserves unwrapped antimeridian coordinates within
//! the overlay engine's representable interval. Zoom rescaling uses exact
//! integer shifts with rounding to nearest, ties away from zero. This
//! module also owns buffered tile and range rectangles and tile coverage
//! arithmetic. See `reference/coordinates.md` for the coordinate contracts.

#[cfg(test)]
use super::RawPolygonFixture as Shape;
use super::polygon::{
    ContourPool, Draft, Fragment, Pinned, PinnedPolygonBuilder, PinnedRef, PinnedRings, Polygon,
    PolygonBuilder,
};
#[cfg(test)]
use super::polygon::{PolygonView, RingRole};
use super::ring::{
    PinnedRingMut, push_nonduplicate, remove_closing_duplicate, ring_has_noncollinear_points,
    ring_is_valid,
};
use super::{Contour, IntPoint};
use crate::geometry::projection::Point;
use crate::geometry::tiles::grid::EXTENT_LOG2;
pub(crate) use crate::geometry::tiles::grid::{
    BUFFER_UNITS as TILE_BUFFER_I32, EXTENT as TILE_EXTENT_I32,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IntRect {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

/// The overlay engine's integer coordinate interval, `[-2^30, 2^30 - 1]`
/// (the in-tree port inherits i_overlay's `-2^(N-2)..=2^(N-2)-1` range for
/// an `N`-bit engine; outside it a coordinate difference or cross product
/// overflows). Every base coordinate the quantizer hands out lies in it.
const BASE_COORD_MIN: i64 = -(1 << 30);
const BASE_COORD_MAX: i64 = (1 << 30) - 1;

/// A polygon with a vertex that is non-finite or quantizes outside the
/// overlay interval. Quantization is unclamped on purpose (antimeridian
/// copies sit outside `[0, 1]`), so representability is a property of the
/// input, not of the grid zoom: an unwrapped OSM path follows its previous
/// vertex and can accumulate many world widths. The whole polygon is refused
/// rather than the offending ring, because dropping one hole would turn it
/// into fill. The refusal concerns numeric representability only; it is not
/// a policy on which geography is supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unrepresentable;

/// Base-grid scale for grid zoom `maxz`. Premise, not checked here: `maxz`
/// is at most the profile top (OSM polygons use the profile top, ocean its
/// fixed z7 and z14 pass grids), so the shift is at most 26 bits.
fn base_scale(maxz: u8) -> i64 {
    1_i64 << (u32::from(maxz) + EXTENT_LOG2)
}

fn coord_is_representable(v: f64, scale: i64) -> bool {
    #[allow(clippy::cast_precision_loss)]
    let r = (v * scale as f64).round();
    #[allow(clippy::cast_precision_loss)]
    let ok = r.is_finite() && r >= BASE_COORD_MIN as f64 && r <= BASE_COORD_MAX as f64;
    ok
}

/// Check every vertex of every ring - inners included even when the outer
/// would collapse - before any quantization.
fn check_representable(
    outer: &[Point],
    inners: &[Vec<Point>],
    maxz: u8,
) -> Result<(), Unrepresentable> {
    let scale = base_scale(maxz);
    let ok = std::iter::once(outer)
        .chain(inners.iter().map(Vec::as_slice))
        .flatten()
        .all(|p| coord_is_representable(p.x, scale) && coord_is_representable(p.y, scale));
    if ok { Ok(()) } else { Err(Unrepresentable) }
}

/// Quantize a polygon the caller already knows to be representable. The one
/// production caller is ocean, whose shapefile reader refuses any point
/// outside normalized `[-1, 2]`; on its z7 and z14 grids that bounds base
/// coordinates at `2^27`, inside the overlay interval.
///
/// Keep the area check here because the low-zoom union combines pieces
/// before individual normalization and requires nonnegative winding per piece.
pub(crate) fn quantize_polygon(
    outer: &[Point],
    inners: &[Vec<Point>],
    maxz: u8,
) -> Option<Polygon<Draft>> {
    check_representable(outer, inners, maxz)
        .expect("ocean points are reader-checked to normalized [-1, 2] on a grid of at most z14");
    let mut pool = ContourPool::default();
    let scale = base_scale(maxz);
    let mut builder = PolygonBuilder::new(&mut pool, 1 + inners.len())
        .push_outer(|ring| fill_quantized_ocean_ring(outer, scale, ring))?;
    for inner in inners {
        builder.push_hole(|ring| fill_quantized_ocean_ring(inner, scale, ring));
    }
    Some(builder.finish())
}

/// Quantize open OSM rings, keeping zero-shoelace crossings for normalization.
pub(crate) fn quantize_polygon_into(
    outer: &[Point],
    inners: &[Vec<Point>],
    maxz: u8,
    pool: &mut ContourPool,
) -> Result<Option<Polygon<Draft>>, Unrepresentable> {
    check_representable(outer, inners, maxz)?;
    let scale = base_scale(maxz);
    let fill = |points: &[Point], ring: &mut Contour| {
        for p in points {
            push_nonduplicate(
                ring,
                IntPoint::new(quantize_coord(p.x, scale), quantize_coord(p.y, scale)),
            );
        }
        remove_closing_duplicate(ring);
        ring_has_noncollinear_points(ring)
    };
    let Some(mut builder) =
        PolygonBuilder::new(pool, 1 + inners.len()).push_outer(|ring| fill(outer, ring))
    else {
        return Ok(None);
    };
    for inner in inners {
        builder.push_hole(|ring| fill(inner, ring));
    }
    Ok(Some(builder.finish()))
}

/// Quantize OSM rings while keeping vertex pin masks aligned to the points.
pub(crate) fn quantize_polygon_pinned_into<'m>(
    outer: &[Point],
    inners: &[Vec<Point>],
    maxz: u8,
    mut pin_test: impl FnMut(&Point) -> bool,
    pool: &mut ContourPool,
    masks: &'m mut PinnedRings,
) -> Result<Option<Pinned<'m, Draft>>, Unrepresentable> {
    if let Err(err) = check_representable(outer, inners, maxz) {
        masks.clear();
        return Err(err);
    }
    let scale = base_scale(maxz);
    let mut fill = |points: &[Point], ring: &mut PinnedRingMut<'_>| {
        for p in points {
            ring.push_nonduplicate(
                IntPoint::new(quantize_coord(p.x, scale), quantize_coord(p.y, scale)),
                pin_test(p),
            );
        }
        ring.remove_closing_duplicate();
        ring_has_noncollinear_points(ring.points())
    };
    let Some(mut builder) = PinnedPolygonBuilder::new(pool, masks, 1 + inners.len())
        .push_outer(|ring| fill(outer, ring))
    else {
        return Ok(None);
    };
    for inner in inners {
        builder.push_hole(|ring| fill(inner, ring));
    }
    Ok(Some(builder.finish()))
}

/// Test-only reference: production rescaling goes through
/// `rescale` (the pyramid always carries pin flags). Same shift-zero rule:
/// a verbatim, unfiltered copy.
#[cfg(test)]
pub(super) fn rescale_shape(shape: &impl PolygonView, shift: u8) -> Option<Polygon<Draft>> {
    let mut pool = ContourPool::default();
    let mut rings = shape.rings();
    let (_, outer) = rings.next()?;
    if shift == 0 {
        return Some(Polygon::copy_from_view(shape, &mut pool));
    }
    let fill = |contour: &Contour, ring: &mut Contour| {
        for &p in contour {
            push_nonduplicate(
                ring,
                IntPoint::new(shift_round(p.x, shift), shift_round(p.y, shift)),
            );
        }
        remove_closing_duplicate(ring);
        ring_is_valid(ring)
    };
    let mut builder =
        PolygonBuilder::new(&mut pool, shape.ring_count()).push_outer(|ring| fill(outer, ring))?;
    for (_, contour) in rings {
        builder.push_hole(|ring| fill(contour, ring));
    }
    Some(builder.finish())
}

/// Rescale one descent fragment into a zoom-space draft, the per-cell entry.
/// Shift zero copies points and masks verbatim, unfiltered, so a zero-area
/// ring survives exactly as it arrived. A positive shift rounds, drops
/// consecutive duplicates, keeps rings passing `ring_is_valid`, orients by
/// role and drops the whole polygon when its outer dies. Storage comes from
/// `pool` and goes back to it through `into_storage` once the cell is done.
pub(super) fn rescale<'m>(
    src: PinnedRef<'_, Fragment>,
    shift: u8,
    pool: &mut ContourPool,
    out_masks: &'m mut PinnedRings,
) -> Option<Pinned<'m, Draft>> {
    if shift == 0 {
        return Some(Pinned::copy_from_ref(src, pool, out_masks));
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
    let mut builder = PinnedPolygonBuilder::new(pool, out_masks, src.ring_count())
        .push_outer(|dst| fill(outer, outer_flags, dst))?;
    for (_, ring, flags) in rings {
        builder.push_hole(|dst| fill(ring, flags, dst));
    }
    Some(builder.finish())
}

fn fill_quantized_ocean_ring(points: &[Point], scale: i64, ring: &mut Contour) -> bool {
    ring.reserve_exact(points.len());
    for p in points {
        push_nonduplicate(
            ring,
            IntPoint::new(quantize_coord(p.x, scale), quantize_coord(p.y, scale)),
        );
    }
    remove_closing_duplicate(ring);
    ring_is_valid(ring)
}

/// Every caller has passed the polygon through `check_representable`, so the
/// rounded value is finite and inside the overlay interval; the debug
/// assertion restates that before the saturating float cast.
fn quantize_coord(v: f64, scale: i64) -> i32 {
    debug_assert!(coord_is_representable(v, scale));
    #[allow(clippy::cast_possible_truncation)]
    let rounded = (v * scale as f64).round() as i64;
    i32::try_from(rounded).expect("a representability-checked base coordinate fits i32")
}

fn shift_round(v: i32, s: u8) -> i32 {
    let half = 1_i64 << (u32::from(s) - 1);
    let v = i64::from(v);
    #[allow(clippy::cast_possible_truncation)]
    if v >= 0 {
        i32::try_from((v + half) >> s).expect("rescaled ocean coordinate fits i32")
    } else {
        -i32::try_from((-v + half) >> s).expect("rescaled ocean coordinate fits i32")
    }
}

#[cfg(test)]
pub(crate) fn shape_bbox(shape: &Shape) -> Option<IntRect> {
    point_bbox(shape.iter().flatten())
}

pub(super) fn point_bbox<'a>(mut points: impl Iterator<Item = &'a IntPoint>) -> Option<IntRect> {
    let first = points.next()?;
    let (mut min_x, mut max_x) = (first.x, first.x);
    let (mut min_y, mut max_y) = (first.y, first.y);
    for p in points {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    Some(IntRect {
        min_x,
        min_y,
        max_x,
        max_y,
    })
}

/// The zoom-grid origin `t * 4096` of tile index `t`. Cell indices come from
/// pyramids at most z14, so the product is far inside i32; the multiply is
/// checked anyway because release builds wrap silently, and an index at or
/// above `2^19` would otherwise yield a wrong origin rather than an abort.
pub(super) fn tile_origin(t: u32) -> i32 {
    i32::try_from(t)
        .ok()
        .and_then(|t| t.checked_mul(TILE_EXTENT_I32))
        .expect("tile origin fits i32")
}

pub(super) fn localize_contour(
    contour: &Contour,
    ox: i32,
    oy: i32,
) -> impl Iterator<Item = (i32, i32)> + '_ {
    contour.iter().map(move |p| (p.x - ox, p.y - oy))
}

pub(super) fn buffered_tile_rect(tx: u32, ty: u32) -> IntRect {
    buffered_cell_rect_base(0, PyramidCell { z: 0, tx, ty })
}

/// How many zoom levels `z` lies above the base grid at `grid_zoom`: one tile
/// at `z` spans `4096 << grid_shift(grid_zoom, z)` base units. Every base-unit
/// tile size, buffer and rescale goes through here.
pub(crate) fn grid_shift(grid_zoom: u8, z: u8) -> u8 {
    assert!(
        z <= grid_zoom,
        "zoom {z} is below the z{grid_zoom} base grid"
    );
    grid_zoom - z
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PyramidCell {
    pub z: u8,
    pub tx: u32,
    pub ty: u32,
}

#[derive(Clone, Copy)]
pub(super) struct RootRange {
    pub(super) tx0: u32,
    pub(super) tx1: u32,
    pub(super) ty0: u32,
    pub(super) ty1: u32,
}

pub(super) fn buffered_range_rect_base(maxz: u8, z: u8, r: RootRange) -> IntRect {
    let tile_size = cell_tile_size_base(maxz, z);
    let buffer = i64::from(TILE_BUFFER_I32) << grid_shift(maxz, z);
    IntRect {
        min_x: i32::try_from(i64::from(r.tx0) * tile_size - buffer).expect("range min x fits i32"),
        min_y: i32::try_from(i64::from(r.ty0) * tile_size - buffer).expect("range min y fits i32"),
        max_x: i32::try_from((i64::from(r.tx1) + 1) * tile_size + buffer)
            .expect("range max x fits i32"),
        max_y: i32::try_from((i64::from(r.ty1) + 1) * tile_size + buffer)
            .expect("range max y fits i32"),
    }
}

/// Halve a rect on its longer axis (tie: x), sharing the cut coordinate.
/// None when the chosen axis has no room left to cut - which, the axis being
/// the longer one, means neither axis does.
pub(super) fn split_rect(rect: IntRect) -> Option<(IntRect, IntRect)> {
    let width = i64::from(rect.max_x) - i64::from(rect.min_x);
    let height = i64::from(rect.max_y) - i64::from(rect.min_y);
    if width >= height {
        let mid = rect.min_x + i32::try_from(width / 2).expect("rect half-width fits i32");
        (mid > rect.min_x).then_some((
            IntRect { max_x: mid, ..rect },
            IntRect { min_x: mid, ..rect },
        ))
    } else {
        let mid = rect.min_y + i32::try_from(height / 2).expect("rect half-height fits i32");
        (mid > rect.min_y).then_some((
            IntRect { max_y: mid, ..rect },
            IntRect { min_y: mid, ..rect },
        ))
    }
}

#[derive(Clone, Copy)]
pub(super) enum Axis {
    X,
    Y,
}

/// Inclusive world-clamped bbox cover in base coordinates. `margin` is in
/// zoom-space units: zero preserves root selection; TILE_BUFFER_I32 bounds
/// buffered descendant emission. Boundary-only contacts may be included, so
/// this is a conservative fanout bound, not a count of nonempty polygons.
pub(crate) fn tile_cover(rect: IntRect, maxz: u8, z: u8, margin: i32) -> (u32, u32, u32, u32) {
    assert!(z <= maxz && margin >= 0);
    let max_tile = (1_u32 << z) - 1;
    let tile_size = cell_tile_size_base(maxz, z);
    let margin = i64::from(margin) << grid_shift(maxz, z);
    let index = |q: i64| {
        u32::try_from(q.div_euclid(tile_size).clamp(0, i64::from(max_tile)))
            .expect("clamped tile index fits u32")
    };
    (
        index(i64::from(rect.min_x) - margin),
        index(i64::from(rect.max_x) + margin),
        index(i64::from(rect.min_y) - margin),
        index(i64::from(rect.max_y) + margin),
    )
}

pub(crate) fn buffered_cell_rect_base(maxz: u8, cell: PyramidCell) -> IntRect {
    buffered_range_rect_base(
        maxz,
        cell.z,
        RootRange {
            tx0: cell.tx,
            tx1: cell.tx,
            ty0: cell.ty,
            ty1: cell.ty,
        },
    )
}

pub(super) fn cell_tile_size_base(maxz: u8, z: u8) -> i64 {
    i64::from(TILE_EXTENT_I32) << grid_shift(maxz, z)
}

#[cfg(test)]
mod tests {
    use super::super::boolean::normalize;
    use super::super::ring::signed_area_2x;
    use super::super::test_support::{assert_winding, p, square_shape};
    use super::*;
    use crate::geometry::polygon::{self, Area, RingOrientation};

    fn merc_ring(coords: &[(f64, f64)]) -> Vec<Point> {
        coords.iter().map(|&(x, y)| Point::new(x, y)).collect()
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn representability_is_the_overlay_interval_on_the_rounded_value() {
        let scale = 1_i64 << 26;
        let s = scale as f64;
        // Exact endpoints: -2^30 is in, 2^30 - 1 is in, 2^30 is out.
        assert!(coord_is_representable(-16.0, scale));
        assert!(coord_is_representable(
            ((1_i64 << 30) - 1) as f64 / s,
            scale
        ));
        assert!(!coord_is_representable(16.0, scale));
        // Rounding across the endpoints decides, not the raw product.
        assert!(coord_is_representable(
            (((1_i64 << 30) - 1) as f64 + 0.4) / s,
            scale
        ));
        assert!(!coord_is_representable(
            (((1_i64 << 30) - 1) as f64 + 0.6) / s,
            scale
        ));
        assert!(!coord_is_representable(
            (-(1_i64 << 30) as f64 - 0.6) / s,
            scale
        ));
        assert!(!coord_is_representable(f64::NAN, scale));
        assert!(!coord_is_representable(f64::INFINITY, scale));
        // -32 world widths used to pass as i32::MIN; it is outside the engine.
        assert!(!coord_is_representable(-32.0, scale));
    }

    #[test]
    fn unrepresentable_inner_refuses_the_whole_polygon_and_clears_buffers() {
        // A collapsed outer (all one point) must not hide an unrepresentable
        // inner; the refusal also clears leftovers from an earlier call.
        let good = merc_ring(&[(0.1, 0.1), (0.1, 0.2), (0.2, 0.2), (0.2, 0.1), (0.1, 0.1)]);
        let collapsed = merc_ring(&[(0.5, 0.5), (0.5, 0.5), (0.5, 0.5), (0.5, 0.5)]);
        let far = merc_ring(&[(40.0, 0.1), (40.0, 0.2), (40.1, 0.2), (40.0, 0.1)]);
        let mut pool = ContourPool::default();
        let good_shape = quantize_polygon_into(&good, &[], 14, &mut pool)
            .expect("in-world")
            .expect("valid outer");
        pool.recycle(good_shape.into_storage());
        assert!(matches!(
            quantize_polygon_into(&collapsed, std::slice::from_ref(&far), 14, &mut pool),
            Err(Unrepresentable)
        ));

        let mut flags = PinnedRings::default();
        let good_shape =
            quantize_polygon_pinned_into(&good, &[], 14, |_| true, &mut pool, &mut flags)
                .expect("in-world")
                .expect("valid outer")
                .unpin();
        pool.recycle(good_shape.into_storage());
        assert!(matches!(
            quantize_polygon_pinned_into(&good, &[far], 14, |_| true, &mut pool, &mut flags),
            Err(Unrepresentable)
        ));
        assert!(flags.is_empty());

        assert!(
            quantize_polygon_into(&collapsed, &[], 14, &mut pool)
                .expect("ordinary collapse is not a refusal")
                .is_none()
        );
    }

    #[test]
    fn quantized_base_pins_follow_duplicate_collapse_and_ring_orientation() {
        let outer = merc_ring(&[
            (0.0, 0.0),
            (0.0, 0.25),
            (0.25, 0.25),
            (0.25, 0.0),
            (0.0, 0.0),
        ]);
        let mut pool = ContourPool::default();
        let mut flags = PinnedRings::default();
        let shape = quantize_polygon_pinned_into(
            &outer,
            &[],
            0,
            |point| point.x <= 0.0 && point.y > 0.0,
            &mut pool,
            &mut flags,
        )
        .expect("an in-world ring is representable")
        .expect("valid outer");
        let pinned: Vec<_> = shape
            .pinned_points()
            .map(|point| (point.x, point.y))
            .collect();
        assert_eq!(pinned, vec![(0, 1024)]);
        assert_eq!(
            polygon::ring_orientation(signed_area_2x(shape.unpin().outer())),
            Some(RingOrientation::Positive)
        );
    }

    #[test]
    fn quantize_polygon_winding_enforced_for_misordered_input() {
        let outer = merc_ring(&[(0.0, 0.0), (0.0, 0.25), (0.25, 0.25), (0.25, 0.0)]);
        let hole = merc_ring(&[(0.05, 0.05), (0.20, 0.05), (0.20, 0.20), (0.05, 0.20)]);
        let shape = quantize_polygon(&outer, &[hole], 0).expect("valid polygon");
        assert_eq!(shape.holes().len(), 1);
        assert_winding(&shape);
    }

    #[test]
    fn quantize_polygon_duplicate_collapse() {
        let outer = merc_ring(&[
            (0.0, 0.0),
            (0.0, 0.0),
            (0.25, 0.0),
            (0.25, 0.25),
            (0.0, 0.25),
            (0.0, 0.0),
        ]);
        let shape = quantize_polygon(&outer, &[], 0).expect("valid polygon");
        assert_eq!(shape.outer().len(), 4);
        assert_ne!(shape.outer().first(), shape.outer().last());
    }

    #[test]
    fn quantize_polygon_ring_collapse_below_3_points_dropped() {
        let outer = merc_ring(&[(0.0, 0.0), (0.25, 0.0), (0.25, 0.0), (0.0, 0.0)]);
        assert!(quantize_polygon(&outer, &[], 0).is_none());
    }

    #[test]
    fn osm_quantization_preserves_zero_area_crossing_for_normalization() {
        let outer = merc_ring(&[(0.25, 0.25), (0.5, 0.5), (0.25, 0.5), (0.5, 0.25)]);
        let expected = vec![vec![
            p(1024, 1024),
            p(2048, 2048),
            p(1024, 2048),
            p(2048, 1024),
        ]];
        assert_eq!(signed_area_2x(&expected[0]).get(), 0);
        assert!(quantize_polygon(&outer, &[], 0).is_none());

        let mut pool = ContourPool::default();
        let shape = quantize_polygon_into(&outer, &[], 0, &mut pool)
            .expect("in-world")
            .expect("crossing outer");
        assert_eq!(shape.outer(), &expected[0]);
        assert!(shape.holes().is_empty());
        pool.recycle(shape.into_storage());

        let mut flags = PinnedRings::default();
        let shape = quantize_polygon_pinned_into(
            &outer,
            &[],
            0,
            |point| point.x < 0.5 && point.y >= 0.5,
            &mut pool,
            &mut flags,
        )
        .expect("in-world")
        .expect("crossing outer");
        assert!(shape.pinned_points().eq([p(1024, 2048)]));
        let shape = shape.unpin().into_storage();
        assert_eq!(shape, expected);

        let lobes = normalize(shape, Area::ZERO);
        assert_eq!(lobes.len(), 2);
        for lobe in &lobes {
            assert_eq!(lobe.len(), 1);
            assert_eq!(lobe[0].len(), 3);
            assert_winding(&Polygon::from_legacy(lobe.clone()).expect("normalized lobe"));
        }
    }

    #[test]
    fn osm_quantization_keeps_simple_ring_winding_and_drops_degenerate_holes() {
        let outer = merc_ring(&[(0.25, 0.25), (0.25, 0.5), (0.5, 0.5), (0.5, 0.25)]);
        let collinear = merc_ring(&[(0.3125, 0.3125), (0.375, 0.375), (0.4375, 0.4375)]);
        let two_distinct = merc_ring(&[
            (0.3125, 0.3125),
            (0.375, 0.375),
            (0.3125, 0.3125),
            (0.375, 0.375),
        ]);
        let mut pool = ContourPool::default();
        let shape = quantize_polygon_into(&outer, &[collinear, two_distinct], 0, &mut pool)
            .expect("in-world")
            .expect("valid outer")
            .into_storage();
        assert_eq!(
            shape,
            vec![vec![
                p(2048, 1024),
                p(2048, 2048),
                p(1024, 2048),
                p(1024, 1024)
            ]]
        );
    }

    #[test]
    fn rescale_shape_s_zero_identity() {
        let shape = square_shape(0, 4096);
        assert_eq!(
            rescale_shape(&shape, 0)
                .expect("outer remains")
                .into_storage(),
            shape
        );
    }

    #[test]
    fn rescale_shape_s_gt_zero_within_one_of_direct_quantization() {
        let outer = merc_ring(&[(0.12345, 0.10), (0.35, 0.10), (0.35, 0.30), (0.12345, 0.30)]);
        let base = quantize_polygon(&outer, &[], 4)
            .expect("valid polygon")
            .into_storage();
        let scaled = rescale_shape(&base, 2).expect("outer remains");
        let direct = quantize_polygon(&outer, &[], 2).expect("valid polygon");
        for (a, b) in scaled.outer().iter().zip(direct.outer()) {
            assert!((a.x - b.x).abs() <= 1, "{} vs {}", a.x, b.x);
            assert!((a.y - b.y).abs() <= 1, "{} vs {}", a.y, b.y);
        }
    }

    #[test]
    fn rescale_shape_duplicate_collapse_after_downshift() {
        let shape = vec![vec![p(0, 0), p(1, 0), p(8, 8), p(0, 8)]];
        let scaled = rescale_shape(&shape, 4).expect("outer remains");
        assert_eq!(scaled.outer(), &vec![p(0, 0), p(1, 1), p(0, 1)]);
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
        let mut rings = shape.into_iter();
        let mut fragment = Polygon::from_clipped_outer(rings.next().expect("outer"), 1);
        fragment.push_clipped_hole(rings.next().expect("hole"));
        let mut flags = PinnedRings::default();
        let paired = flags.fill_for(&fragment, |role, ring, pins| {
            pins.resize(ring.len(), role == RingRole::Hole);
        });
        let mut out_flags = PinnedRings::default();
        assert!(rescale(paired, 2, &mut ContourPool::default(), &mut out_flags).is_none());
        assert!(out_flags.is_empty());
    }

    #[test]
    fn quantize_corrects_same_winding_outer_and_hole() {
        let outer = merc_ring(&[(0.0, 0.0), (0.25, 0.0), (0.25, 0.25), (0.0, 0.25)]);
        let hole = merc_ring(&[(0.05, 0.05), (0.20, 0.05), (0.20, 0.20), (0.05, 0.20)]);
        let shape = quantize_polygon(&outer, &[hole], 0).expect("valid polygon");
        assert_winding(&shape);
    }

    #[test]
    fn antimeridian_quantization_is_unclamped() {
        let scale = 1_i32 << (14 + 12);
        let outer = merc_ring(&[
            (1.000_01, 0.500_00),
            (1.000_05, 0.500_00),
            (1.000_05, 0.500_04),
            (1.000_01, 0.500_04),
            (1.000_01, 0.500_00),
        ]);
        let shape = quantize_polygon(&outer, &[], 14).expect("valid polygon");
        assert!(shape.outer().iter().any(|p| p.x > scale));
        let shape_z = rescale_shape(&shape, 1).expect("outer remains");
        let mut scratch = super::super::IntEmitScratch::new();
        let mut fixed = Vec::new();
        super::super::boolean::normalize_into(&mut scratch, shape_z, Area::ZERO, &mut fixed);
        let bbox = fixed[0].bbox();
        let mut clipped = Vec::new();
        super::super::boolean::intersect_rect_into(
            &mut scratch,
            &fixed[0],
            bbox,
            Area::ZERO,
            &mut clipped,
        );
        assert!(!clipped.is_empty());
    }

    #[test]
    fn buffered_cover_bounds_intersecting_cells_and_preserves_roots() {
        // Each bbox fits within a single z2 tile. Check both sides of its
        // edges, world clamping, and an exact buffer boundary.
        for (lo, hi) in [
            (4100, 4200),
            (3980, 4000),
            (4224, 4300),
            (-20, 20),
            (16370, 16400),
        ] {
            let rect = IntRect {
                min_x: lo,
                min_y: lo,
                max_x: hi,
                max_y: hi,
            };
            let (x0, x1, y0, y1) = tile_cover(rect, 2, 2, TILE_BUFFER_I32);
            for ty in 0..4 {
                for tx in 0..4 {
                    let cell = buffered_cell_rect_base(2, PyramidCell { z: 2, tx, ty });
                    if rect.min_x < cell.max_x
                        && rect.max_x > cell.min_x
                        && rect.min_y < cell.max_y
                        && rect.max_y > cell.min_y
                    {
                        assert!(tx >= x0 && tx <= x1 && ty >= y0 && ty <= y1);
                    }
                }
            }
        }
        let rect = IntRect {
            min_x: 4100,
            min_y: 4100,
            max_x: 4200,
            max_y: 4200,
        };
        assert_eq!(tile_cover(rect, 2, 2, 0), (1, 1, 1, 1));
        assert_eq!(tile_cover(rect, 2, 2, TILE_BUFFER_I32), (0, 1, 0, 1));
    }
}
