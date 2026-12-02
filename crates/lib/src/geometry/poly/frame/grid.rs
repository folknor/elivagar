//! Validated base grids, cell addresses and polygon quantization.
//!
//! Base units are MVT extent units at the grid zoom `G`: OSM polygons use
//! the profile's top zoom, ocean the top zoom of its pass (7 or 14). The grid
//! is a const parameter, so a z7 value cannot meet a z14 one. Quantization
//! preserves unwrapped antimeridian coordinates within the overlay engine's
//! representable interval and refuses the whole polygon otherwise. This
//! module also owns buffered cell and range rectangles and tile cover
//! arithmetic. See `reference/coordinates.md` for the coordinate contracts.

use super::super::polygon::{
    ContourPool, Draft, Pinned, PinnedPolygonBuilder, PinnedRings, Polygon, PolygonBuilder, Rect,
};
use super::super::ring::{
    PinnedRingMut, push_nonduplicate, remove_closing_duplicate, ring_has_noncollinear_points,
    ring_is_valid,
};
use super::super::space::{TILE_BUFFER_I32, TILE_EXTENT_I32};
use super::super::{Contour, IntPoint};
use super::{Base, Space};
use crate::geometry::projection::Point;
use crate::geometry::tiles::grid::EXTENT_LOG2;
use crate::tiling::MAX_ZOOM;

/// The overlay engine's integer coordinate interval, `[-2^30, 2^30 - 1]`
/// (the in-tree port inherits i_overlay's `-2^(N-2)..=2^(N-2)-1` range for
/// an `N`-bit engine; outside it a coordinate difference or cross product
/// overflows). Every base coordinate the quantizer hands out lies in it.
const BASE_COORD_MIN: i64 = -(1 << 30);
const BASE_COORD_MAX: i64 = (1 << 30) - 1;

pub(crate) fn translate_x(point: IntPoint, shift: i64) -> Result<IntPoint, Unrepresentable> {
    let x = i64::from(point.x) + shift;
    if !(BASE_COORD_MIN..=BASE_COORD_MAX).contains(&x) {
        return Err(Unrepresentable);
    }
    Ok(IntPoint::new(
        i32::try_from(x).map_err(|_| Unrepresentable)?,
        point.y,
    ))
}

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
    scale: i64,
) -> Result<(), Unrepresentable> {
    let ok = std::iter::once(outer)
        .chain(inners.iter().map(Vec::as_slice))
        .flatten()
        .all(|p| coord_is_representable(p.x, scale) && coord_is_representable(p.y, scale));
    if ok { Ok(()) } else { Err(Unrepresentable) }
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

/// The grid's one rounding rule, in grid units: nearest, ties away from zero.
#[allow(clippy::cast_precision_loss)] // The scale is a power of two at most 2^26.
fn round_to_grid(v: f64, scale: i64) -> f64 {
    (v * scale as f64).round()
}

/// Every caller has passed the polygon through `check_representable`, so the
/// rounded value is finite and inside the overlay interval; the debug
/// assertion restates that before the saturating float cast.
fn quantize_coord(v: f64, scale: i64) -> i32 {
    debug_assert!(coord_is_representable(v, scale));
    #[allow(clippy::cast_possible_truncation)]
    let rounded = round_to_grid(v, scale) as i64;
    i32::try_from(rounded).expect("a representability-checked base coordinate fits i32")
}

/// A grid whose world, buffered cells and shifts fit the integer engine.
#[derive(Clone, Copy)]
pub(crate) struct Grid<const G: u8>(());

impl<const G: u8> Grid<G> {
    const VALID: () = assert!(G <= MAX_ZOOM);
    pub(crate) const SCALE: i64 = {
        let () = Self::VALID;
        1_i64 << (G as u32 + EXTENT_LOG2)
    };

    #[allow(clippy::new_without_default)]
    pub(crate) const fn new() -> Self {
        let () = Self::VALID;
        Self(())
    }

    pub(crate) const fn space(self) -> Space<Base<G>> {
        Space::new()
    }

    pub(crate) const fn shift(self, z: u8) -> u8 {
        assert!(z <= G, "zoom is below the base grid");
        G - z
    }

    pub(crate) fn cell(self, z: u8, tx: u32, ty: u32) -> Option<Cell<G>> {
        if z > G || tx >= (1 << z) || ty >= (1 << z) {
            return None;
        }
        Some(Cell { z, tx, ty })
    }

    pub(crate) fn tile_size(self, z: u8) -> i64 {
        i64::from(TILE_EXTENT_I32) << self.shift(z)
    }

    /// Inclusive world-clamped cover. The margin is in zoom-space units.
    pub(crate) fn cover(self, rect: Rect<Base<G>>, z: u8, margin: i32) -> CellRange<G> {
        assert!(margin >= 0);
        let tile_size = self.tile_size(z);
        let max_tile = (1_u32 << z) - 1;
        let margin = i64::from(margin) << self.shift(z);
        let index = |q: i64| {
            u32::try_from(q.div_euclid(tile_size).clamp(0, i64::from(max_tile)))
                .expect("clamped tile index fits u32")
        };
        CellRange {
            z,
            tx0: index(i64::from(rect.min_x()) - margin),
            tx1: index(i64::from(rect.max_x()) + margin),
            ty0: index(i64::from(rect.min_y()) - margin),
            ty1: index(i64::from(rect.max_y()) + margin),
        }
    }

    pub(crate) fn buffered_rect(self, cell: Cell<G>) -> Rect<Base<G>> {
        self.buffered_range_rect(CellRange {
            z: cell.z,
            tx0: cell.tx,
            tx1: cell.tx,
            ty0: cell.ty,
            ty1: cell.ty,
        })
    }

    pub(crate) fn buffered_range_rect(self, range: CellRange<G>) -> Rect<Base<G>> {
        let tile_size = self.tile_size(range.z);
        let buffer = i64::from(TILE_BUFFER_I32) << self.shift(range.z);
        let lower =
            |i| i32::try_from(i64::from(i) * tile_size - buffer).expect("range min fits i32");
        let upper =
            |i| i32::try_from((i64::from(i) + 1) * tile_size + buffer).expect("range max fits i32");
        Rect::new(
            self.space(),
            lower(range.tx0),
            lower(range.ty0),
            upper(range.tx1),
            upper(range.ty1),
        )
    }

    pub(crate) fn ocean_outer_collapses(self, outer: &[Point]) -> bool {
        self.quantize_ocean(outer, &[]).is_none()
    }
    /// Quantize a polygon the caller already knows to be representable. The one
    /// production caller is ocean, whose shapefile reader refuses any point
    /// outside normalized `[-1, 2]`; on its z7 and z14 grids that bounds base
    /// coordinates at `2^27`, inside the overlay interval.
    ///
    /// Keep the area check here because the low-zoom union combines pieces
    /// before individual normalization and requires nonnegative winding per piece.
    pub(crate) fn quantize_ocean(
        self,
        outer: &[Point],
        inners: &[Vec<Point>],
    ) -> Option<Polygon<Base<G>, Draft>> {
        check_representable(outer, inners, Self::SCALE).expect(
            "ocean points are reader-checked to normalized [-1, 2] on a grid of at most z14",
        );
        let mut pool = ContourPool::default();
        let scale = Self::SCALE;
        let mut builder = PolygonBuilder::new(self.space(), &mut pool, 1 + inners.len())
            .push_outer(|ring| fill_quantized_ocean_ring(outer, scale, ring))?;
        for inner in inners {
            builder.push_hole(|ring| fill_quantized_ocean_ring(inner, scale, ring));
        }
        Some(builder.finish())
    }

    /// Quantize one point, refusing it if it falls outside the overlay interval.
    /// Snap a normalized point onto the grid without leaving f64: the point
    /// `quantize_point` would encode, dequantized, wherever that succeeds,
    /// and never refused. Exact, because the scale is a power of two.
    #[allow(clippy::cast_precision_loss)] // The scale is a power of two at most 2^26.
    pub(crate) fn snap_point(self, point: Point) -> Point {
        let scale = Self::SCALE as f64;
        Point::new(
            round_to_grid(point.x, Self::SCALE) / scale,
            round_to_grid(point.y, Self::SCALE) / scale,
        )
    }

    pub(crate) fn quantize_point(self, point: Point) -> Result<IntPoint, Unrepresentable> {
        let scale = Self::SCALE;
        if !coord_is_representable(point.x, scale) || !coord_is_representable(point.y, scale) {
            return Err(Unrepresentable);
        }
        Ok(IntPoint::new(
            quantize_coord(point.x, scale),
            quantize_coord(point.y, scale),
        ))
    }

    /// Quantize open OSM rings, keeping zero-shoelace crossings for normalization.
    pub(crate) fn quantize_into(
        self,
        outer: &[Point],
        inners: &[Vec<Point>],
        pool: &mut ContourPool,
    ) -> Result<Option<Polygon<Base<G>, Draft>>, Unrepresentable> {
        check_representable(outer, inners, Self::SCALE)?;
        let scale = Self::SCALE;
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
        let Some(mut builder) = PolygonBuilder::new(self.space(), pool, 1 + inners.len())
            .push_outer(|ring| fill(outer, ring))
        else {
            return Ok(None);
        };
        for inner in inners {
            builder.push_hole(|ring| fill(inner, ring));
        }
        Ok(Some(builder.finish()))
    }

    /// Quantize OSM rings while keeping vertex pin masks aligned to the points.
    /// `pin_masks` holds one mask per ring, outer first, each index-parallel
    /// to its ring's points.
    pub(crate) fn quantize_pinned_into<'m>(
        self,
        outer: &[Point],
        inners: &[Vec<Point>],
        pin_masks: &[&[bool]],
        pool: &mut ContourPool,
        masks: &'m mut PinnedRings,
    ) -> Result<Option<Pinned<'m, Base<G>, Draft>>, Unrepresentable> {
        if let Err(err) = check_representable(outer, inners, Self::SCALE) {
            masks.clear();
            return Err(err);
        }
        debug_assert_eq!(pin_masks.len(), 1 + inners.len());
        let scale = Self::SCALE;
        let fill = |points: &[Point], flags: &[bool], ring: &mut PinnedRingMut<'_>| {
            debug_assert_eq!(points.len(), flags.len());
            for (p, &flag) in points.iter().zip(flags) {
                ring.push_nonduplicate(
                    IntPoint::new(quantize_coord(p.x, scale), quantize_coord(p.y, scale)),
                    flag,
                );
            }
            ring.remove_closing_duplicate();
            ring_has_noncollinear_points(ring.points())
        };
        let Some(mut builder) =
            PinnedPolygonBuilder::new(self.space(), pool, masks, 1 + inners.len())
                .push_outer(|ring| fill(outer, pin_masks[0], ring))
        else {
            return Ok(None);
        };
        for (inner, flags) in inners.iter().zip(&pin_masks[1..]) {
            builder.push_hole(|ring| fill(inner, flags, ring));
        }
        Ok(Some(builder.finish()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cell<const G: u8> {
    z: u8,
    tx: u32,
    ty: u32,
}

impl<const G: u8> Cell<G> {
    pub(crate) const fn z(self) -> u8 {
        self.z
    }
    pub(crate) const fn tx(self) -> u32 {
        self.tx
    }
    pub(crate) const fn ty(self) -> u32 {
        self.ty
    }

    pub(in crate::geometry::poly) fn children(self) -> Option<[Self; 4]> {
        if self.z == G {
            return None;
        }
        let z = self.z + 1;
        let tx = self.tx * 2;
        let ty = self.ty * 2;
        Some([
            Self { z, tx, ty },
            Self { z, tx: tx + 1, ty },
            Self { z, tx, ty: ty + 1 },
            Self {
                z,
                tx: tx + 1,
                ty: ty + 1,
            },
        ])
    }
}

/// Segment tree over compressed row edges: the covered row length of the
/// sweep's active ranges.
struct CoverTree<'a> {
    ys: &'a [u64],
    cover: Vec<i32>,
    len: Vec<u64>,
}

impl CoverTree<'_> {
    fn update(&mut self, node: usize, l: usize, r: usize, lo: usize, hi: usize, delta: i32) {
        if hi <= l || r <= lo {
            return;
        }
        if lo <= l && r <= hi {
            self.cover[node] += delta;
        } else {
            let mid = (l + r) / 2;
            self.update(2 * node, l, mid, lo, hi, delta);
            self.update(2 * node + 1, mid, r, lo, hi, delta);
        }
        self.len[node] = if self.cover[node] > 0 {
            self.ys[r] - self.ys[l]
        } else if r - l == 1 {
            0
        } else {
            self.len[2 * node] + self.len[2 * node + 1]
        };
    }
}

/// Inclusive, world-clamped range of cells at one zoom.
#[derive(Clone, Copy)]
pub(crate) struct CellRange<const G: u8> {
    z: u8,
    tx0: u32,
    tx1: u32,
    ty0: u32,
    ty1: u32,
}

impl<const G: u8> CellRange<G> {
    pub(in crate::geometry) fn inclusive(z: u8, x: (u32, u32), y: (u32, u32)) -> Self {
        Self {
            z,
            tx0: x.0,
            tx1: x.1,
            ty0: y.0,
            ty1: y.1,
        }
    }

    pub(crate) fn count(self) -> u64 {
        u64::from(self.tx1.saturating_add(1).saturating_sub(self.tx0))
            * u64::from(self.ty1.saturating_add(1).saturating_sub(self.ty0))
    }

    /// Distinct cells in the union of `ranges`, which must share one zoom.
    /// An area-of-union sweep over half-open cell intervals, so overlapping
    /// ranges count each cell once.
    pub(crate) fn union_count(ranges: &[Self]) -> u64 {
        match ranges {
            [] => return 0,
            [one] => return one.count(),
            _ => {}
        }
        debug_assert!(ranges.iter().all(|r| r.z == ranges[0].z));
        let mut ys: Vec<u64> = ranges
            .iter()
            .flat_map(|r| [u64::from(r.ty0), u64::from(r.ty1) + 1])
            .collect();
        ys.sort_unstable();
        ys.dedup();
        let slot = |y: u64| ys.binary_search(&y).expect("edge was collected");
        let mut events: Vec<(u64, i32, usize, usize)> = Vec::with_capacity(2 * ranges.len());
        for r in ranges {
            let (lo, hi) = (slot(u64::from(r.ty0)), slot(u64::from(r.ty1) + 1));
            events.push((u64::from(r.tx0), 1, lo, hi));
            events.push((u64::from(r.tx1) + 1, -1, lo, hi));
        }
        events.sort_unstable_by_key(|e| e.0);
        let mut tree = CoverTree {
            ys: &ys,
            cover: vec![0; 4 * ys.len()],
            len: vec![0; 4 * ys.len()],
        };
        let segments = ys.len() - 1;
        let mut total = 0;
        let mut prev_x = events[0].0;
        for (x, delta, lo, hi) in events {
            total += tree.len[1] * (x - prev_x);
            tree.update(1, 0, segments, lo, hi, delta);
            prev_x = x;
        }
        total
    }

    /// Inclusive `(tx0, tx1)` and `(ty0, ty1)`.
    pub(crate) fn bounds(self) -> ((u32, u32), (u32, u32)) {
        ((self.tx0, self.tx1), (self.ty0, self.ty1))
    }

    /// The cell at `(tx, ty)`, which must lie in the range.
    pub(crate) fn cell(self, tx: u32, ty: u32) -> Cell<G> {
        debug_assert!((self.tx0..=self.tx1).contains(&tx) && (self.ty0..=self.ty1).contains(&ty));
        Cell { z: self.z, tx, ty }
    }

    pub(crate) fn cells(self) -> impl Iterator<Item = Cell<G>> {
        (self.ty0..=self.ty1)
            .flat_map(move |ty| (self.tx0..=self.tx1).map(move |tx| Cell { z: self.z, tx, ty }))
    }

    pub(in crate::geometry::poly) fn singleton(self) -> Option<Cell<G>> {
        (self.tx0 == self.tx1 && self.ty0 == self.ty1).then_some(Cell {
            z: self.z,
            tx: self.tx0,
            ty: self.ty0,
        })
    }

    pub(in crate::geometry::poly) fn bisect(self) -> [Self; 2] {
        if self.tx1 - self.tx0 >= self.ty1 - self.ty0 {
            let mid = self.tx0 + (self.tx1 - self.tx0) / 2;
            [
                Self { tx1: mid, ..self },
                Self {
                    tx0: mid + 1,
                    ..self
                },
            ]
        } else {
            let mid = self.ty0 + (self.ty1 - self.ty0) / 2;
            [
                Self { ty1: mid, ..self },
                Self {
                    ty0: mid + 1,
                    ..self
                },
            ]
        }
    }
}

#[cfg(test)]
mod cell_tests {
    use super::*;

    #[test]
    fn grid_cell_refuses_out_of_range_indices_and_zooms() {
        let grid = Grid::<7>::new();
        assert!(grid.cell(7, 127, 127).is_some());
        assert!(grid.cell(7, 128, 0).is_none());
        assert!(grid.cell(7, 0, 128).is_none());
        assert!(grid.cell(8, 0, 0).is_none());
        assert!(grid.cell(255, 0, 0).is_none());
        assert!(grid.cell(7, 0, 0).expect("in-range").children().is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::poly::boolean::normalize;
    use crate::geometry::poly::ring::signed_area_2x;
    use crate::geometry::poly::test_support::{assert_winding, fixture, p};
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
        let good_shape = Grid::<14>::new()
            .quantize_into(&good, &[], &mut pool)
            .expect("in-world")
            .expect("valid outer");
        pool.recycle(good_shape.into_storage());
        assert!(matches!(
            Grid::<14>::new().quantize_into(&collapsed, std::slice::from_ref(&far), &mut pool),
            Err(Unrepresentable)
        ));

        let mut flags = PinnedRings::default();
        let good_shape = Grid::<14>::new()
            .quantize_pinned_into(
                &good,
                &[],
                &[&vec![true; good.len()]],
                &mut pool,
                &mut flags,
            )
            .expect("in-world")
            .expect("valid outer")
            .unpin();
        pool.recycle(good_shape.into_storage());
        assert!(matches!(
            Grid::<14>::new().quantize_pinned_into(
                &good,
                &[far],
                &[&[], &[]],
                &mut pool,
                &mut flags
            ),
            Err(Unrepresentable)
        ));
        assert!(flags.is_empty());

        assert!(
            Grid::<14>::new()
                .quantize_into(&collapsed, &[], &mut pool)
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
        let shape = Grid::<0>::new()
            .quantize_pinned_into(
                &outer,
                &[],
                &[&outer
                    .iter()
                    .map(|point| point.x <= 0.0 && point.y > 0.0)
                    .collect::<Vec<_>>()],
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
        let shape = Grid::<0>::new()
            .quantize_ocean(&outer, &[hole])
            .expect("valid polygon");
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
        let shape = Grid::<0>::new()
            .quantize_ocean(&outer, &[])
            .expect("valid polygon");
        assert_eq!(shape.outer().len(), 4);
        assert_ne!(shape.outer().first(), shape.outer().last());
    }

    #[test]
    fn quantize_polygon_ring_collapse_below_3_points_dropped() {
        let outer = merc_ring(&[(0.0, 0.0), (0.25, 0.0), (0.25, 0.0), (0.0, 0.0)]);
        assert!(Grid::<0>::new().quantize_ocean(&outer, &[]).is_none());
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
        assert!(Grid::<0>::new().quantize_ocean(&outer, &[]).is_none());

        let mut pool = ContourPool::default();
        let shape = Grid::<0>::new()
            .quantize_into(&outer, &[], &mut pool)
            .expect("in-world")
            .expect("crossing outer");
        assert_eq!(shape.outer(), &expected[0]);
        assert!(shape.holes().is_empty());
        pool.recycle(shape.into_storage());

        let mut flags = PinnedRings::default();
        let shape = Grid::<0>::new()
            .quantize_pinned_into(
                &outer,
                &[],
                &[&outer
                    .iter()
                    .map(|point| point.x < 0.5 && point.y >= 0.5)
                    .collect::<Vec<_>>()],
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
            assert_winding(
                &fixture(Grid::<0>::new().space(), lobe.clone()).expect("normalized lobe"),
            );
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
        let shape = Grid::<0>::new()
            .quantize_into(&outer, &[collinear, two_distinct], &mut pool)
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
    fn quantize_corrects_same_winding_outer_and_hole() {
        let outer = merc_ring(&[(0.0, 0.0), (0.25, 0.0), (0.25, 0.25), (0.0, 0.25)]);
        let hole = merc_ring(&[(0.05, 0.05), (0.20, 0.05), (0.20, 0.20), (0.05, 0.20)]);
        let shape = Grid::<0>::new()
            .quantize_ocean(&outer, &[hole])
            .expect("valid polygon");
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
        let shape = Grid::<14>::new()
            .quantize_ocean(&outer, &[])
            .expect("valid polygon");
        assert!(shape.outer().iter().any(|p| p.x > scale));
        let raw = crate::geometry::poly::space::rescale_shape(&shape.into_storage(), 1)
            .expect("outer remains");
        let shape_z = fixture(Grid::<13>::new().space(), raw).expect("outer");
        let mut scratch = crate::geometry::poly::IntEmitScratch::new();
        let mut fixed = Vec::new();
        crate::geometry::poly::boolean::normalize_into(
            &mut scratch,
            shape_z,
            Area::ZERO,
            &mut fixed,
        );
        let bbox = fixed[0].bbox();
        let mut clipped = Vec::new();
        crate::geometry::poly::boolean::intersect_rect_into(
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
            let grid = Grid::<2>::new();
            let rect = Rect::new(grid.space(), lo, lo, hi, hi);
            let range = grid.cover(rect, 2, TILE_BUFFER_I32);
            for ty in 0..4 {
                for tx in 0..4 {
                    let address = grid.cell(2, tx, ty).expect("fixture cell");
                    let cell = grid.buffered_rect(address);
                    if rect.min_x() < cell.max_x()
                        && rect.max_x() > cell.min_x()
                        && rect.min_y() < cell.max_y()
                        && rect.max_y() > cell.min_y()
                    {
                        assert!(range.cells().any(|cell| cell == address));
                    }
                }
            }
        }
        let grid = Grid::<2>::new();
        let rect = Rect::new(grid.space(), 4100, 4100, 4200, 4200);
        assert_eq!(grid.cover(rect, 2, 0).singleton(), grid.cell(2, 1, 1));
        let buffered: Vec<_> = grid.cover(rect, 2, TILE_BUFFER_I32).cells().collect();
        let expected: Vec<_> = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .into_iter()
            .map(|(tx, ty)| grid.cell(2, tx, ty).expect("fixture cell"))
            .collect();
        assert_eq!(buffered, expected);
        assert_eq!(grid.cover(rect, 2, TILE_BUFFER_I32).count(), 4);
    }
}
