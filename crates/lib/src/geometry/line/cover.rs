use super::{BaseRect, OSM_GRID};
use crate::geometry::poly::frame::grid::CellRange;
use crate::geometry::poly::space::TILE_BUFFER_I32;
use crate::tiling::MAX_ZOOM;

/// Cells at `z` whose closed buffered rect meets `bbox`, clamped to the world.
/// The low bound subtracts one so the tile whose buffered upper edge equals
/// `min` is included. `None` when either axis misses the world.
/// Unlike `Grid::cover`, which keeps the polygon pyramid's exclusive rule.
pub(crate) fn line_cover(bbox: BaseRect, z: u8) -> Option<CellRange<MAX_ZOOM>> {
    let shift = OSM_GRID.shift(z);
    let size = OSM_GRID.tile_size(z);
    let buffer = i64::from(TILE_BUFFER_I32) << shift;
    let last = (1_i64 << z) - 1;
    let axis = |lo: i32, hi: i32| {
        let first = (i64::from(lo) - buffer - 1).div_euclid(size).max(0);
        let last = (i64::from(hi) + buffer).div_euclid(size).min(last);
        if first > last {
            return None;
        }
        Some((
            u32::try_from(first).expect("world-clamped first tile"),
            u32::try_from(last).expect("world-clamped last tile"),
        ))
    };
    Some(CellRange::inclusive(
        z,
        axis(bbox.min_x(), bbox.max_x())?,
        axis(bbox.min_y(), bbox.max_y())?,
    ))
}
