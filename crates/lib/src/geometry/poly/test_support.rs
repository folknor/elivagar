use super::ring::signed_area_2x;
use super::{IntPoint, Shape, Shapes};
use crate::geometry::polygon::{self, RingOrientation};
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

pub(super) fn assert_winding(shape: &Shape) {
    assert_eq!(
        polygon::ring_role(signed_area_2x(&shape[0])),
        Some(RingOrientation::Positive)
    );
    for hole in &shape[1..] {
        assert_eq!(
            polygon::ring_role(signed_area_2x(hole)),
            Some(RingOrientation::Negative)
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
