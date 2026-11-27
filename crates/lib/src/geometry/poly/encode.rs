//! Direct tile-local synthesis for a fully covered buffered cell.

use super::IntEmitScratch;
use super::space::{TILE_BUFFER_I32, TILE_EXTENT_I32};
use crate::mvt;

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
