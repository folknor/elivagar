use super::frame::{Space, SpaceTag};
use super::polygon::{Draft, Fragment, Polygon};
use super::ring::signed_area_2x;
use super::{IntPoint, RawPolygonFixture as Shape, RawPolygonFixtures as Shapes};
use crate::geometry::polygon;
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay::{IntOverlayOptions, Overlay, ShapeType};
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::i_float::int::point::IntPoint as OraclePoint;

pub(super) fn p(x: i32, y: i32) -> IntPoint {
    IntPoint::new(x, y)
}

pub(super) fn square_shape(min: i32, max: i32) -> Shape {
    vec![vec![p(min, min), p(max, min), p(max, max), p(min, max)]]
}

pub(super) fn assert_winding<Sp, St>(shape: &Polygon<Sp, St>) {
    for (role, ring) in shape.rings() {
        assert_eq!(
            polygon::ring_orientation(signed_area_2x(ring)),
            Some(role.orientation()),
        );
    }
}

// The in-tree engine's IntPoint and the dev-dep i_overlay XOR oracle's
// IntPoint are now distinct types; convert at the boundary.
fn to_oracle_shape(shape: &Shape) -> Vec<Vec<OraclePoint>> {
    shape
        .iter()
        .map(|c| c.iter().map(|q| OraclePoint::new(q.x, q.y)).collect())
        .collect()
}

pub(super) fn shape(outer: &[(i32, i32)], inners: &[&[(i32, i32)]]) -> Shape {
    let mut out = Vec::with_capacity(1 + inners.len());
    out.push(outer.iter().map(|&(x, y)| p(x, y)).collect());
    for inner in inners {
        out.push(inner.iter().map(|&(x, y)| p(x, y)).collect());
    }
    out
}

pub(super) fn xor_shapes_area(a: &Shapes, b: &Shapes) -> u128 {
    let options = IntOverlayOptions {
        output_direction: i_overlay::core::overlay::ContourDirection::CounterClockwise,
        min_output_area: 0,
        ..Default::default()
    };
    let mut overlay = Overlay::new_custom(0, options, Default::default());
    for shape in a {
        overlay.add_source(&to_oracle_shape(shape), ShapeType::Subject);
    }
    for shape in b {
        overlay.add_source(&to_oracle_shape(shape), ShapeType::Clip);
    }
    let result = overlay.overlay(OverlayRule::Xor, FillRule::NonZero);
    result
        .iter()
        .flatten()
        .map(|ring| {
            let ours: Vec<IntPoint> = ring.iter().map(|q| IntPoint::new(q.x, q.y)).collect();
            signed_area_2x(&ours).true_area().get()
        })
        .sum()
}

pub(crate) fn fixture<Sp: SpaceTag>(space: Space<Sp>, raw: Shape) -> Option<Polygon<Sp, Draft>> {
    Polygon::from_fixture(space, raw)
}

pub(super) fn fragment_fixture<Sp: SpaceTag>(
    space: Space<Sp>,
    raw: Shape,
) -> Polygon<Sp, Fragment> {
    let mut rings = raw.into_iter();
    let mut result =
        Polygon::from_clipped_outer(space, rings.next().expect("fixture outer"), rings.len());
    for ring in rings {
        result.push_clipped_hole(ring);
    }
    result
}
