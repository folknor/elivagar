use super::{BaseRect, OSM_GRID};
use crate::geometry::poly::frame::grid::CellRange;
use crate::geometry::poly::space::TILE_BUFFER_I32;
use crate::tiling::MAX_ZOOM;

/// Cells at `z` whose closed buffered rect meets `bbox`, clamped to the world.
/// The low bound subtracts one so the tile whose buffered upper edge equals
/// `min` is included. `None` when either axis misses the world.
/// Unlike `Grid::cover`, which keeps the polygon pyramid's exclusive rule.
pub(crate) fn line_cover(bbox: BaseRect, z: u8) -> Option<CellRange<MAX_ZOOM>> {
    Some(CellRange::inclusive(
        z,
        cover_axis(i64::from(bbox.min_x()), i64::from(bbox.max_x()), z)?,
        cover_axis(i64::from(bbox.min_y()), i64::from(bbox.max_y()), z)?,
    ))
}

/// One axis of [`line_cover`]: the world-clamped inclusive index range of
/// tiles at `z` whose closed buffered interval meets `[lo, hi]`.
pub(crate) fn cover_axis(lo: i64, hi: i64, z: u8) -> Option<(u32, u32)> {
    let shift = OSM_GRID.shift(z);
    let size = OSM_GRID.tile_size(z);
    let buffer = i64::from(TILE_BUFFER_I32) << shift;
    let world_last = (1_i64 << z) - 1;
    let first = (lo - buffer - 1).div_euclid(size).max(0);
    let last = (hi + buffer).div_euclid(size).min(world_last);
    if first > last {
        return None;
    }
    Some((
        u32::try_from(first).expect("world-clamped first tile"),
        u32::try_from(last).expect("world-clamped last tile"),
    ))
}
