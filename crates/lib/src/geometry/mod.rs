//! Mercator projection, clipping and simplification for vector tile generation.
//!
//! [`line`] and [`poly`] emit geometry from a shared integer quantizer. See
//! `reference/coordinates.md` for coordinate spaces and conversions.

pub(crate) mod line;
pub(crate) mod line_merge;
pub(crate) mod math;
pub(crate) mod multipolygon;
pub(crate) mod overlay;
pub(crate) mod poly;
pub mod polygon;
pub mod projection;
pub(crate) mod rotation;
pub(crate) mod surface;
pub(crate) mod tile_geom;
pub mod tiles;

/// OSM lines, points and polygons quantize on the profile's top-zoom grid
/// whatever the run's zoom window, so a narrowed archive's geometry matches
/// a full build's.
pub(crate) const OSM_GRID: poly::frame::grid::Grid<{ crate::tiling::MAX_ZOOM }> =
    poly::frame::grid::Grid::new();

// ---------------------------------------------------------------------------
// Tests (see geometry_tests.rs)
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "../geometry_tests.rs"]
mod tests;
