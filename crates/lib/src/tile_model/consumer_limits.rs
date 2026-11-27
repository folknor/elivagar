//! Tile consumer limits that must be enforced during geometry emission.

/// The most rings one classified polygon may carry. MapLibre's
/// `classifyRings` clamps `EARCUT_MAX_RINGS = 500` for each outer ring and
/// its following opposite-wound holes. It silently drops all but the 500
/// largest rings of any polygon over the cap. The earcut oracle only sees
/// the retained rings.
///
/// Each outer ring in a multi-geometry feature starts a polygon with its
/// own budget. The geometry pyramid enforces the cap at emission by
/// bisecting the clip rectangle of a normalized shape over the limit.
///
/// `scripts/validate/ring-cap-census.mjs` uses the same `classifyRings`
/// grouping and gates at zero polygons over this limit.
pub(crate) const MAX_FEATURE_RINGS: usize = 500;
