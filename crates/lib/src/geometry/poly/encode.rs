//! Translate pyramid fragments into tile-local coordinates and encode their
//! rings as MVT commands. Full cells use a buffered rectangular ring.

use super::space::{TILE_BUFFER_I32, TILE_EXTENT_I32, localize_contour, tile_origin};
use super::{Contour, IntEmitScratch, Shape};
use crate::geometry::polygon::{self, Area2x, RingOrientation};
use crate::mvt;
use std::ops::Range;

pub(super) fn encode_tile_shape(
    tile_shape: &Shape,
    tx: u32,
    ty: u32,
    scratch: &mut IntEmitScratch,
    sink: &mut dyn FnMut(u32, u32, &[u32]),
) {
    let ox = tile_origin(tx);
    let oy = tile_origin(ty);
    scratch.tile_points.clear();
    scratch.tile_ranges.clear();
    for (i, contour) in tile_shape.iter().enumerate() {
        if contour.len() < 3 {
            continue;
        }
        append_translated_ring(
            contour,
            ox,
            oy,
            i == 0,
            &mut scratch.tile_points,
            &mut scratch.tile_ranges,
        );
    }
    if scratch.tile_ranges.is_empty() {
        return;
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
    clockwise: bool,
    points: &mut Vec<(i32, i32)>,
    ranges: &mut Vec<Range<usize>>,
) {
    // Tile y grows down, so positive shoelace is the rendered clockwise role.
    let start = points.len();
    points.extend(localize_contour(contour, ox, oy));
    if points[start..].first() != points[start..].last()
        && let Some(&first) = points.get(start)
    {
        points.push(first);
    }
    let expected = if clockwise {
        RingOrientation::Positive
    } else {
        RingOrientation::Negative
    };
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
