//! Translate pyramid fragments into tile-local coordinates and encode their
//! rings as MVT commands. Full cells use a buffered rectangular ring.

use super::polygon::{Draft, Normalized, Polygon, RingRole};
use super::ring::{contour_area_is_below, is_convex_ring};
use super::space::{TILE_BUFFER_I32, TILE_EXTENT_I32, localize_contour, tile_origin};
use super::{Contour, IntEmitScratch};
use crate::geometry::polygon::{self, Area, Area2x};
use crate::mvt;
use crate::tile_model::consumer_limits::MAX_FEATURE_RINGS;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) struct Encodable<'a>(&'a [Contour]);

impl<'a> Encodable<'a> {
    pub(super) fn normalized(polygon: &'a Polygon<Normalized>) -> Self {
        debug_assert!(polygon.ring_count() <= MAX_FEATURE_RINGS);
        Self(polygon.encoding_rings())
    }
}

pub(super) enum ConvexAdmission<'a> {
    Encode(Encodable<'a>),
    Discard,
    Normalize,
}

pub(super) fn admit_convex(polygon: &Polygon<Draft>, min_area: Area) -> ConvexAdmission<'_> {
    if !polygon.holes().is_empty() || !is_convex_ring(polygon.outer()) {
        ConvexAdmission::Normalize
    } else if contour_area_is_below(polygon.outer(), min_area) {
        ConvexAdmission::Discard
    } else {
        ConvexAdmission::Encode(Encodable(polygon.encoding_rings()))
    }
}

pub(super) fn encode_tile_shape(
    tile_shape: Encodable<'_>,
    tx: u32,
    ty: u32,
    scratch: &mut IntEmitScratch,
    sink: &mut dyn FnMut(u32, u32, &[u32]),
) {
    let ox = tile_origin(tx);
    let oy = tile_origin(ty);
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
    if !scratch.geom_buf.is_empty() {
        sink(tx, ty, &scratch.geom_buf);
    }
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
    points.extend(localize_contour(contour, ox, oy));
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

#[hotpath::measure]
pub(super) fn emit_full_tile(
    tx: u32,
    ty: u32,
    scratch: &mut IntEmitScratch,
    sink: &mut dyn FnMut(u32, u32, &[u32]),
) {
    scratch.tile_points.clear();
    scratch.tile_ranges.clear();
    scratch.tile_points.extend_from_slice(&[
        (-TILE_BUFFER_I32, -TILE_BUFFER_I32),
        (TILE_EXTENT_I32 + TILE_BUFFER_I32, -TILE_BUFFER_I32),
        (
            TILE_EXTENT_I32 + TILE_BUFFER_I32,
            TILE_EXTENT_I32 + TILE_BUFFER_I32,
        ),
        (-TILE_BUFFER_I32, TILE_EXTENT_I32 + TILE_BUFFER_I32),
        (-TILE_BUFFER_I32, -TILE_BUFFER_I32),
    ]);
    scratch.tile_ranges.push(0..scratch.tile_points.len());
    mvt::encode_polygon_ranges(
        &mut scratch.geom_buf,
        &scratch.tile_points,
        &scratch.tile_ranges,
    );
    if !scratch.geom_buf.is_empty() {
        sink(tx, ty, &scratch.geom_buf);
    }
}
