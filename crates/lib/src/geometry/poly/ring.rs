//! Integer polygon ring cleanup, orientation and area checks. Pin masks
//! pair each vertex with its protection flag through cleanup and rescaling.

use super::space::Axis;
use super::{Contour, IntEmitScratch, IntPoint, Shape, Shapes};
use crate::geometry::polygon::{self, Area, Area2x, RingOrientation};

/// Reused per-ring pin masks. A mask is paired with a contour only through
/// `PinnedRing`, which checks the point-for-point invariant before use.
#[derive(Default)]
pub(crate) struct PinnedRings {
    pub(super) rings: Vec<Vec<bool>>,
}

impl PinnedRings {
    pub(crate) fn fill_for_shape(
        &mut self,
        shape: &Shape,
        mut fill: impl FnMut(usize, &Contour, &mut Vec<bool>),
    ) {
        self.rings.resize_with(shape.len(), Vec::new);
        for (idx, (points, pins)) in shape.iter().zip(&mut self.rings).enumerate() {
            pins.clear();
            fill(idx, points, pins);
            PinnedRing::new(points, pins);
        }
        self.rings.truncate(shape.len());
    }

    pub(crate) fn validate_for(&self, shape: &Shape) {
        assert_eq!(
            self.rings.len(),
            shape.len(),
            "pinned ring count does not match shape ring count"
        );
        for (points, pins) in shape.iter().zip(&self.rings) {
            PinnedRing::new(points, pins);
        }
    }

    /// Iterate pinned coordinates only after checking every ring and mask.
    pub(crate) fn pinned_points_for<'a>(
        &'a self,
        shape: &'a Shape,
    ) -> impl Iterator<Item = &'a IntPoint> + 'a {
        self.validate_for(shape);
        (0..shape.len()).flat_map(move |idx| self.ring_for(shape, idx).pinned_points())
    }

    pub(super) fn ring_for<'a>(&'a self, shape: &'a Shape, idx: usize) -> PinnedRing<'a> {
        let points = &shape[idx];
        PinnedRing::new(points, &self.rings[idx])
    }

    pub(super) fn prepare(&mut self, ring_count: usize) {
        self.rings.resize_with(ring_count, Vec::new);
        self.rings.truncate(ring_count);
        for pins in &mut self.rings {
            pins.clear();
        }
    }

    pub(super) fn clear_contents(&mut self) {
        for pins in &mut self.rings {
            pins.clear();
        }
    }

    pub(super) fn truncate(&mut self, ring_count: usize) {
        self.rings.truncate(ring_count);
    }

    pub(super) fn ring_flags_mut(&mut self, idx: usize) -> &mut Vec<bool> {
        &mut self.rings[idx]
    }

    pub(super) fn copy_for_shape(&mut self, shape: &Shape, source: &Self) {
        source.validate_for(shape);
        self.prepare(shape.len());
        for (idx, points) in shape.iter().enumerate() {
            self.rings[idx].extend_from_slice(&source.rings[idx]);
            PinnedRing::new(points, &self.rings[idx]);
        }
    }
}

/// A contour and the point-aligned pin mask that constrains its simplification.
pub(super) struct PinnedRing<'a> {
    pub(super) points: &'a Contour,
    pub(super) flags: &'a [bool],
}

impl<'a> PinnedRing<'a> {
    pub(super) fn new(points: &'a Contour, flags: &'a [bool]) -> Self {
        assert_eq!(
            points.len(),
            flags.len(),
            "pinned ring point count does not match pin flag count"
        );
        Self { points, flags }
    }

    fn pinned_points(self) -> impl Iterator<Item = &'a IntPoint> + 'a {
        self.points
            .iter()
            .zip(self.flags)
            .filter_map(|(point, &pinned)| pinned.then_some(point))
    }

    pub(super) fn flags(&self) -> &'a [bool] {
        self.flags
    }
}

pub(super) struct PinnedRingMut<'a> {
    points: &'a mut Contour,
    flags: &'a mut Vec<bool>,
}

impl<'a> PinnedRingMut<'a> {
    pub(super) fn new(points: &'a mut Contour, flags: &'a mut Vec<bool>) -> Self {
        assert_eq!(
            points.len(),
            flags.len(),
            "pinned ring point count does not match pin flag count"
        );
        Self { points, flags }
    }

    pub(super) fn push_nonduplicate(&mut self, point: IntPoint, pinned: bool) {
        if self.points.last().copied() == Some(point) {
            *self
                .flags
                .last_mut()
                .expect("a repeated point has a paired pin flag") |= pinned;
        } else {
            self.points.push(point);
            self.flags.push(pinned);
        }
    }

    pub(super) fn remove_closing_duplicate(&mut self) {
        if self.points.len() >= 2 && self.points.first() == self.points.last() {
            let last = self.flags.pop().expect("closing point has a pin flag");
            *self.flags.first_mut().expect("first point has a pin flag") |= last;
            self.points.pop();
        }
    }

    pub(super) fn orient(&mut self, outer: bool) {
        let expected = if outer {
            RingOrientation::Positive
        } else {
            RingOrientation::Negative
        };
        if polygon::should_reverse(signed_area_2x(self.points), expected) {
            self.points.reverse();
            self.flags.reverse();
        }
    }

    pub(super) fn points(&self) -> &Contour {
        self.points
    }
}

pub(super) fn push_nonduplicate(ring: &mut Contour, point: IntPoint) {
    if ring.last().copied() != Some(point) {
        ring.push(point);
    }
}

pub(super) fn remove_closing_duplicate(ring: &mut Contour) {
    if ring.len() >= 2 && ring.first() == ring.last() {
        ring.pop();
    }
}

/// A raw OSM ring can enclose fill even when its signed shoelace sum
/// cancels. Only rings with a noncollinear triple can enclose fill.
pub(super) fn ring_has_noncollinear_points(ring: &Contour) -> bool {
    let mut points = ring.iter();
    let Some(first) = points.next() else {
        return false;
    };
    let Some(second) = points.find(|point| *point != first) else {
        return false;
    };
    points.any(|point| {
        polygon::triangle_area_2x((first.x, first.y), (second.x, second.y), (point.x, point.y))
            != Area2x::ZERO
    })
}

pub(super) fn ring_is_valid(ring: &Contour) -> bool {
    if ring.len() < 3 || polygon::ring_role(signed_area_2x(ring)).is_none() {
        return false;
    }
    // Distinct-point count saturating at 3, tracked in a fixed array: this
    // runs per ring inside the clean/rescale hot paths (millions of calls
    // per build), so it must not heap-allocate.
    let mut unique = [IntPoint::new(0, 0); 3];
    let mut count = 0usize;
    for &p in ring {
        if !unique[..count].contains(&p) {
            unique[count] = p;
            count += 1;
            if count >= 3 {
                return true;
            }
        }
    }
    false
}

pub(super) fn orient_ring(ring: &mut Contour, outer: bool) {
    let expected = if outer {
        RingOrientation::Positive
    } else {
        RingOrientation::Negative
    };
    if polygon::should_reverse(signed_area_2x(ring), expected) {
        ring.reverse();
    }
}

pub(crate) fn signed_area_2x(ring: &Contour) -> Area2x {
    polygon::signed_area_2x(ring.iter().map(|point| (point.x, point.y)))
}

pub(super) fn clean_shapes_in_place(
    scratch: &mut IntEmitScratch,
    shapes: &mut Shapes,
    min_area: Area,
) {
    let mut write = 0usize;
    for read in 0..shapes.len() {
        clean_shape_in_place(scratch, &mut shapes[read], min_area);
        if shapes[read].first().is_some_and(|outer| outer.len() >= 3) {
            if write != read {
                shapes.swap(write, read);
            }
            write += 1;
        }
    }
    scratch.recycle_shapes_from(shapes, write);
}

pub(super) fn clean_shape_in_place(
    scratch: &mut IntEmitScratch,
    shape: &mut Shape,
    min_area: Area,
) {
    let mut write = 0usize;
    for read in 0..shape.len() {
        clean_contour_in_place(&mut shape[read]);
        if ring_is_valid(&shape[read]) && true_area(&shape[read]).meets(min_area) {
            orient_ring(&mut shape[read], read == 0);
            if write != read {
                shape.swap(write, read);
            }
            write += 1;
        } else if read == 0 {
            // Overlay output still obeys the outer-then-holes contract.
            scratch.recycle_contours_from(shape, 0);
            return;
        }
    }
    scratch.recycle_contours_from(shape, write);
}

fn clean_contour_in_place(ring: &mut Contour) {
    if ring.is_empty() {
        return;
    }
    let mut write = 1usize;
    for read in 1..ring.len() {
        if ring[read] != ring[write - 1] {
            ring[write] = ring[read];
            write += 1;
        }
    }
    ring.truncate(write);
    remove_closing_duplicate(ring);
}

fn true_area(ring: &Contour) -> Area {
    signed_area_2x(ring).true_area()
}

pub(super) fn point_in_contour(x: i32, y: i32, ring: &Contour) -> bool {
    if ring.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = ring.len() - 1;
    for i in 0..ring.len() {
        let a = ring[j];
        let b = ring[i];
        if point_on_segment(x, y, a, b) {
            return true;
        }
        let yi = a.y;
        let yj = b.y;
        if (yi > y) != (yj > y) {
            let lhs = i128::from(x - a.x) * i128::from(yj - yi);
            let rhs = i128::from(b.x - a.x) * i128::from(y - yi);
            if (yj > yi && lhs < rhs) || (yj < yi && lhs > rhs) {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

fn point_on_segment(x: i32, y: i32, a: IntPoint, b: IntPoint) -> bool {
    let px = i128::from(x);
    let py = i128::from(y);
    let ax = i128::from(a.x);
    let ay = i128::from(a.y);
    let bx = i128::from(b.x);
    let by = i128::from(b.y);
    (px - ax) * (by - ay) == (py - ay) * (bx - ax)
        && px >= ax.min(bx)
        && px <= ax.max(bx)
        && py >= ay.min(by)
        && py <= ay.max(by)
}

pub(super) fn contour_area_is_below(ring: &Contour, min_area: Area) -> bool {
    true_area(ring).below_nonzero_minimum(min_area)
}

pub(super) fn is_convex_single_ring(shape: &Shape) -> bool {
    if shape.len() != 1 || shape[0].len() < 3 {
        return false;
    }
    is_convex_ring(&shape[0])
}

/// True only for a genuinely convex, simple ring - a sound gate for
/// skipping normalization at emission.
///
/// Two conditions, both necessary, together sufficient:
/// 1. No reflex vertex: every consecutive-triple cross product shares one
///    nonzero sign (collinear triples skipped).
/// 2. Exactly one revolution: the edge-direction vector's x-component
///    changes sign exactly twice around the ring, and its y-component
///    exactly twice.
///
/// Condition 1 ALONE is unsound - a self-intersecting spiral that laps
/// more than once turns the same way at every vertex yet is non-simple,
/// and earcut mis-tessellates it (the land-layer defect this replaces).
/// Condition 2 is the discrete "winds exactly once": a convex polygon
/// splits into two x-monotone chains at its leftmost/rightmost vertices
/// (two x-flips) and two y-monotone chains (two y-flips); a lapping ring
/// flips four or more times.
fn is_convex_ring(ring: &Contour) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut sign = 0_i8;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let c = ring[(i + 2) % n];
        let cross = polygon::triangle_area_2x((a.x, a.y), (b.x, b.y), (c.x, c.y)).get();
        if cross == 0 {
            continue;
        }
        let this_sign = if cross > 0 { 1 } else { -1 };
        if sign == 0 {
            sign = this_sign;
        } else if sign != this_sign {
            return false;
        }
    }
    if sign == 0 {
        return false;
    }
    direction_flips(ring, Axis::X) == 2 && direction_flips(ring, Axis::Y) == 2
}

/// Count sign changes of one edge-vector component around the cyclic ring,
/// skipping zero components (vertical edges for X, horizontal for Y).
fn direction_flips(ring: &Contour, axis: Axis) -> u32 {
    let comp = |a: IntPoint, b: IntPoint| -> i32 {
        let d = match axis {
            Axis::X => i64::from(b.x) - i64::from(a.x),
            Axis::Y => i64::from(b.y) - i64::from(a.y),
        };
        #[allow(clippy::cast_possible_truncation)]
        let sign = d.signum() as i32;
        sign
    };
    let n = ring.len();
    let mut signs: Vec<i32> = Vec::with_capacity(n);
    for i in 0..n {
        let s = comp(ring[i], ring[(i + 1) % n]);
        if s != 0 {
            signs.push(s);
        }
    }
    let m = signs.len();
    if m < 2 {
        return 0;
    }
    let mut flips = 0;
    for i in 0..m {
        if signs[i] != signs[(i + 1) % m] {
            flips += 1;
        }
    }
    flips
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{p, square_shape};
    use super::*;

    #[test]
    #[should_panic(expected = "pinned ring point count does not match pin flag count")]
    fn pinned_rings_reject_mask_desynchronization() {
        let shape = square_shape(0, 100);
        let pins = PinnedRings {
            rings: vec![vec![false; 3]],
        };
        pins.validate_for(&shape);
    }

    #[test]
    #[should_panic(expected = "pinned ring count does not match shape ring count")]
    fn pinned_point_iteration_rejects_missing_ring_masks() {
        let shape = square_shape(0, 100);
        let pins = PinnedRings::default();
        assert_eq!(pins.pinned_points_for(&shape).count(), 0);
    }

    #[test]
    fn clean_shape_does_not_promote_holes_after_outer_area_rejection() {
        // A malformed overlay result still must not promote its hole.
        let mut shape = vec![
            vec![p(0, 0), p(1, 0), p(1, 1), p(0, 1)],
            vec![p(4, 4), p(4, 12), p(12, 12), p(12, 4)],
        ];
        clean_shape_in_place(&mut IntEmitScratch::new(), &mut shape, Area::from_u64(2));
        assert!(shape.is_empty());
    }

    #[test]
    fn clean_shape_still_rejects_zero_area_contours() {
        let mut shape = square_shape(0, 20);
        shape.push(vec![p(5, 5), p(15, 15), p(5, 15), p(15, 5)]);
        clean_shape_in_place(&mut IntEmitScratch::new(), &mut shape, Area::ZERO);
        assert_eq!(shape, square_shape(0, 20));
    }

    #[test]
    fn is_convex_ring_rejects_all_same_turn_spiral() {
        // A self-intersecting ring that turns left at every vertex yet
        // laps more than once - the class that slipped through the old
        // cross-product-only test and shipped non-simple land polygons
        // past normalization. All consecutive turns are left (positive
        // cross), so the reflex check alone accepts it; the revolution
        // check must reject it.
        let spiral: Contour = vec![
            p(0, 0),
            p(100, 10),
            p(90, 110),
            p(-10, 100),
            p(-20, -20),
            p(130, -30),
            p(140, 140),
        ];
        // Confirm every turn is the same direction (the old test's basis).
        let n = spiral.len();
        let mut sign = 0_i8;
        let mut all_same = true;
        for i in 0..n {
            let a = spiral[i];
            let b = spiral[(i + 1) % n];
            let c = spiral[(i + 2) % n];
            let cross = polygon::triangle_area_2x((a.x, a.y), (b.x, b.y), (c.x, c.y)).get();
            if cross == 0 {
                continue;
            }
            let s = if cross > 0 { 1 } else { -1 };
            if sign == 0 {
                sign = s;
            } else if sign != s {
                all_same = false;
            }
        }
        assert!(
            all_same,
            "test fixture must be all-same-turn to be meaningful"
        );
        // The sound test rejects it (more than one revolution).
        assert!(!is_convex_ring(&spiral), "spiral must not read as convex");
        // A genuine convex ring still passes.
        let square: Contour = vec![p(0, 0), p(100, 0), p(100, 100), p(0, 100)];
        assert!(is_convex_ring(&square), "square must read as convex");
        let pentagon: Contour = vec![p(50, 0), p(100, 40), p(80, 100), p(20, 100), p(0, 40)];
        assert!(
            is_convex_ring(&pentagon),
            "convex pentagon must read as convex"
        );
    }
}
