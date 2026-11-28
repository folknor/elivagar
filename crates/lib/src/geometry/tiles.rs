use super::projection::WORLD_EDGE_SLACK;
use super::projection::{MercBbox, Point};

/// Integer tile grid shared by geometry, encoders and decoder defaults.
pub(crate) mod grid {
    pub const EXTENT_LOG2: u32 = 12;
    pub const EXTENT: i32 = 1 << EXTENT_LOG2;
    pub const BUFFER_UNITS: i32 = 128;
}

/// Find all tiles at a given zoom level that intersect the given Mercator bbox.
///
/// Returns a list of `(tile_x, tile_y)` pairs.
#[cfg(test)]
pub fn tiles_for_bbox(bbox: &MercBbox, zoom: u8) -> Vec<(u32, u32)> {
    let mut tiles = Vec::new();
    for_each_tile_in_bbox(bbox, zoom, |tx, ty| tiles.push((tx, ty)));
    tiles
}

/// The inclusive tile index range `(tx_min, tx_max, ty_min, ty_max)` a bbox
/// covers at `zoom`, or `None` when the bbox misses the world.
///
/// A bbox is admitted only if it meets `[-S, 1 + S]` on both axes (`S` is
/// `WORLD_EDGE_SLACK`), compared so that a NaN bound refuses. Admitted
/// indices are floored and clamped to the world edge. Refusing rather than
/// clamping is what keeps every emitted point near its tile: a point lying
/// beyond the world would otherwise clamp onto the edge tile and encode far
/// outside it. Lines select their tiles from the base grid instead
/// (`geometry/line/cover.rs`), with the same refusal.
///
/// Premise, not checked here: the bbox is ordered and was folded from finite
/// coordinates (OSM input is fixed-point and label points are checked finite
/// before emission); a min/max fold can hide a NaN vertex.
#[inline]
pub(crate) fn tile_range(bbox: &MercBbox, zoom: u8) -> Option<(u32, u32, u32, u32)> {
    let lo = -WORLD_EDGE_SLACK;
    let hi = 1.0 + WORLD_EDGE_SLACK;
    let meets = bbox.max_x >= lo && bbox.min_x <= hi && bbox.max_y >= lo && bbox.min_y <= hi;
    if !meets {
        return None;
    }
    let z_scale = f64::from(1u32 << zoom);
    let max_tile = (1u32 << zoom).saturating_sub(1);
    Some((
        clamp_tile(bbox.min_x * z_scale, max_tile),
        clamp_tile(bbox.max_x * z_scale, max_tile),
        clamp_tile(bbox.min_y * z_scale, max_tile),
        clamp_tile(bbox.max_y * z_scale, max_tile),
    ))
}

/// Iterate tiles for a bbox without allocating a Vec. A bbox that misses the
/// world yields nothing (see `tile_range`).
#[inline]
pub fn for_each_tile_in_bbox<F>(bbox: &MercBbox, zoom: u8, mut f: F)
where
    F: FnMut(u32, u32),
{
    let Some((tx_min, tx_max, ty_min, ty_max)) = tile_range(bbox, zoom) else {
        return;
    };
    for ty in ty_min..=ty_max {
        for tx in tx_min..=tx_max {
            f(tx, ty);
        }
    }
}

/// Clamp a floating-point tile coordinate to `[0, max_tile]` and floor to u32.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(super) fn clamp_tile(val: f64, max_tile: u32) -> u32 {
    let floored = val.floor();
    if floored < 0.0 {
        0
    } else if floored > f64::from(max_tile) {
        max_tile
    } else {
        floored as u32
    }
}

/// Compute a `MercBbox` bounding box from a slice of Mercator points.
pub(crate) fn merc_bbox(points: &[Point]) -> MercBbox {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for p in points {
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    MercBbox {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}
