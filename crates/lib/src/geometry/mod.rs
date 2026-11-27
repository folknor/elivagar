//! Mercator projection, clipping and simplification for vector tile generation.
//!
//! Line geometry uses the projection, clipping and Douglas-Peucker helpers.
//! Polygon emission uses the shared integer path in [`poly`]. See
//! `reference/coordinates.md` for coordinate spaces and conversions.

pub mod clip;
pub(crate) mod line_merge;
pub(crate) mod overlay;
pub(crate) mod poly;
pub mod polygon;
pub mod projection;
pub mod simplify;
pub(crate) mod surface;
pub mod tiles;

// Compatibility paths for existing pipeline callers and overlay tests.
pub(crate) mod pyramid {
    pub(crate) use super::poly::pyramid::RingCapError;
}
#[cfg(test)]
pub(crate) mod int_ocean {
    pub(crate) use super::poly::boolean::normalize;
    pub(crate) use super::poly::space::IntRect;
}

// ---------------------------------------------------------------------------
// Tests (see geometry_tests.rs)
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "../geometry_tests.rs"]
mod tests;
