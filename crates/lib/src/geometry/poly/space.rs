//! Integer rectangle helpers and rounding shared by integer geometry.

use super::IntPoint;
use super::frame::{Space, SpaceTag};
use super::polygon::Rect;
pub(crate) use crate::geometry::tiles::grid::{
    BUFFER_UNITS as TILE_BUFFER_I32, EXTENT as TILE_EXTENT_I32,
};

pub(in crate::geometry) fn shift_round(v: i32, s: u8) -> i32 {
    debug_assert!(s > 0);
    let half = 1_i64 << (u32::from(s) - 1);
    let v = i64::from(v);
    #[allow(clippy::cast_possible_truncation)]
    if v >= 0 {
        i32::try_from((v + half) >> s).expect("rescaled coordinate fits i32")
    } else {
        -i32::try_from((-v + half) >> s).expect("rescaled coordinate fits i32")
    }
}

pub(in crate::geometry) fn point_bbox<'a, Sp: SpaceTag>(
    space: Space<Sp>,
    mut points: impl Iterator<Item = &'a IntPoint>,
) -> Option<Rect<Sp>> {
    let first = points.next()?;
    let (mut min_x, mut max_x) = (first.x, first.x);
    let (mut min_y, mut max_y) = (first.y, first.y);
    for p in points {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    Some(Rect::new(space, min_x, min_y, max_x, max_y))
}

/// Halve a rect on its longer axis (tie: x), sharing the cut coordinate.
/// None when the chosen axis has no room left to cut - which, the axis being
/// the longer one, means neither axis does.
pub(super) fn split_rect<Sp: SpaceTag>(rect: Rect<Sp>) -> Option<(Rect<Sp>, Rect<Sp>)> {
    let width = i64::from(rect.max_x()) - i64::from(rect.min_x());
    let height = i64::from(rect.max_y()) - i64::from(rect.min_y());
    if width >= height {
        let mid = rect.min_x() + i32::try_from(width / 2).expect("rect half-width fits i32");
        (mid > rect.min_x()).then_some((
            Rect::new(rect.space(), rect.min_x(), rect.min_y(), mid, rect.max_y()),
            Rect::new(rect.space(), mid, rect.min_y(), rect.max_x(), rect.max_y()),
        ))
    } else {
        let mid = rect.min_y() + i32::try_from(height / 2).expect("rect half-height fits i32");
        (mid > rect.min_y()).then_some((
            Rect::new(rect.space(), rect.min_x(), rect.min_y(), rect.max_x(), mid),
            Rect::new(rect.space(), rect.min_x(), mid, rect.max_x(), rect.max_y()),
        ))
    }
}

#[derive(Clone, Copy)]
pub(in crate::geometry) enum Axis {
    X,
    Y,
}

#[cfg(test)]
pub(super) fn rescale_shape(
    shape: &super::RawPolygonFixture,
    shift: u8,
) -> Option<super::RawPolygonFixture> {
    use super::polygon::RingRole;
    use super::ring::{orient_ring, push_nonduplicate, remove_closing_duplicate, ring_is_valid};

    if shift == 0 {
        return (!shape.is_empty()).then(|| shape.clone());
    }
    let mut result = Vec::with_capacity(shape.len());
    for (index, source) in shape.iter().enumerate() {
        let mut ring = Vec::new();
        for point in source {
            push_nonduplicate(
                &mut ring,
                IntPoint::new(shift_round(point.x, shift), shift_round(point.y, shift)),
            );
        }
        remove_closing_duplicate(&mut ring);
        if ring_is_valid(&ring) {
            orient_ring(&mut ring, RingRole::at(index));
            result.push(ring);
        } else if index == 0 {
            return None;
        }
    }
    (!result.is_empty()).then_some(result)
}

/// Exact rational crossing, rounding the displacement from the endpoint
/// with the smaller clipped-axis coordinate to nearest, ties away from zero.
/// Canonical endpoint order makes shared edges bit-identical even when two
/// rings traverse them oppositely. It is independent of the kept half-plane,
/// so both halves of a partition also retain the same cut coordinate.
///
/// The topology engine rounds ties differently, and no rule here can match
/// it: its rule depends on which segment its sort order makes the target, so
/// anchoring at the rect side's first endpoint agrees for one rect and
/// disagrees once the side starts past the subject edge. The line clipper
/// shares this rule, which depends only on the segment and the cut.
pub(in crate::geometry) fn crossing_point(
    a: IntPoint,
    b: IntPoint,
    axis: Axis,
    bound: i32,
) -> IntPoint {
    let forward = match axis {
        Axis::X => a.x < b.x,
        Axis::Y => a.y < b.y,
    };
    let (a, b) = if forward { (a, b) } else { (b, a) };
    match axis {
        Axis::X => {
            let num = (i128::from(b.y) - i128::from(a.y)) * (i128::from(bound) - i128::from(a.x));
            let den = i128::from(b.x) - i128::from(a.x);
            let y = i128::from(a.y) + round_div(num, den);
            IntPoint::new(bound, i32::try_from(y).expect("clip crossing fits i32"))
        }
        Axis::Y => {
            let num = (i128::from(b.x) - i128::from(a.x)) * (i128::from(bound) - i128::from(a.y));
            let den = i128::from(b.y) - i128::from(a.y);
            let x = i128::from(a.x) + round_div(num, den);
            IntPoint::new(i32::try_from(x).expect("clip crossing fits i32"), bound)
        }
    }
}

fn round_div(num: i128, den: i128) -> i128 {
    let (n, d) = if den < 0 { (-num, -den) } else { (num, den) };
    if n >= 0 {
        (n + d / 2) / d
    } else {
        -((-n + d / 2) / d)
    }
}
