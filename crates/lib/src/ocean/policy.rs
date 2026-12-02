//! Ocean pyramid parameters and durable artifact version policy.
//!
//! [`OCEAN_POLICY_VERSION`] records the policy history, including the v3
//! low-zoom union and the v4 ring-cap partition. The version covers changes
//! throughout the producer path, including
//! shapefile projection and ring grouping, band rounding, the low-zoom
//! union, feature ordering, pyramid descent, overlay and MVT encoding.

use crate::geometry::poly::frame::grid::{Cell, Grid};
use crate::geometry::poly::policy::{PolygonPolicy, Simplify, ZoomPolicy};
use crate::geometry::poly::pyramid::{PyramidParams, PyramidZooms};
use crate::geometry::polygon::{Area2x, MIN_POLY_AREA_AREA, RENDER_PX};

/// Bump whenever a change affects durable ocean tile bytes.
///
/// v2: the ocean path's Visvalingam simplifier. The VW landing changed
/// durable ocean tile bytes without bumping this, so a DP-era artifact
/// kept key-validating and served the pre-VW coastline spikes on every
/// artifact-active run for three days before a human spotted one at
/// z5. The version is the code half of the artifact key: shapefile
/// hashes catch input rotations, this constant is the declared stand-in
/// for "the geometry pipeline changed", and forgetting it converts a
/// loud key mismatch into silently stale world geometry.
///
/// v3: low-zoom source pieces are unioned before descent. The source
/// shapefiles arrive pre-split into grid cells, and per-piece descent
/// simplified each cell's copy of a shared coastline independently and
/// applied the per-zoom min-area drop per cell fragment - at z2 that
/// rendered as seam wedges on every cell edge and half-peninsula spikes
/// where one side of a split landform fell under min-area (the corpus
/// z2-x2-y1 finding, 2026-07-19).
///
/// v4: polygons over the MapLibre 500-ring clamp are partitioned by rect
/// bisection; previously their smallest islands were invisible to
/// MapLibre-semantics consumers.
///
/// v5: the polygon engine picks up upstream i_overlay's 8.1.1 through 9.0.0
/// fixes. The fragment splitter no longer drops crossings and collinear
/// overlaps that round into a neighbouring column, and splits vertical
/// segments on column borders against the correct group. Collinear output
/// cleanup now runs after hole binding, so a hole can no longer be bound to
/// the wrong shape where two result shapes touch.
///
/// v6: rescaling, DP simplification and shape cleanup discard the whole
/// polygon when its original outer dies, rather than promoting a surviving
/// hole. Ocean uses this shared engine, including cleanup after overlay;
/// pre-split source cells and low-zoom union do not prove these paths
/// unreachable. Existing v5 artifacts must be rebuilt before use, followed
/// by rotation of the artifact-active corpus contract.
///
/// v7: rect-clip crossings round displacements from the endpoint with the
/// smaller clipped-axis coordinate. Opposite traversals of a shared edge
/// now cut at the same integer point instead of leaving a one-unit fill gap.
/// Existing artifacts must be rebuilt, then the artifact-active corpus
/// contract must be rotated with the newly adjudicated output.
///
/// v8: full-tile fills use a reserved canonical ID, distinct from source piece
/// IDs. Canonical zero IDs could alias piece 0 fragments when slightly
/// overlapping source cells contribute to the same tile. Existing artifacts
/// must be rebuilt before use.
///
/// v9: the overlay engine's snapping follows i_overlay 9.2.0 (a rounded
/// crossing near its exact position stays pure instead of snapping to a
/// segment end; axis-aligned crossings round instead of truncating). That
/// port changed ocean tile bytes but shipped without a bump, so v8
/// artifacts built before and after it shared one key with different
/// content - found when a rebuilt v8 artifact disagreed with the
/// artifact-active corpus baseline it key-matched. Rebuild, then rotate.
///
/// v10: the fast rectangle clipper keeps contours down to the exact path's
/// zero-area floor instead of dropping doubled area 1, and singleton
/// pyramid roots are clipped to their buffered rect when their bbox leaves
/// it (world-edge geometry). Confirmed by rebuilding: the world artifact
/// gained one unique z13 and six unique z14 tiles over v9.
/// v11: typed payload and logical tie order. Ocean features with equal
/// key and id may reorder inside a tile.
/// v12: a fast rectangle cut that splits the outer into several components
/// while any hole survives defers to the exact boolean, because snapped
/// outers can overlap and no point probe certifies which one owns a hole.
/// v13: every fast rectangle pass that rounds a crossing is certified
/// against all rings of the shape; a rounded edge whose sweep could reach
/// another ring, another rounded edge or its own ring sends the shape to the
/// exact boolean.
/// v14: the certificate's sweep triangle uses the one-sided half-unit base
/// the rounding direction gives, and an on-line segment covering that whole
/// base (a hole crossing on the outer's bridge) no longer refuses, so far
/// fewer cuts go to the boolean and their bytes change.
/// v15: a fast cut that splits the outer while holes survive keeps the fast
/// path when every hole's owner is certified by checked separation (traces
/// disjoint from every other outer, zero signed winding both ways), instead
/// of always deferring to the exact boolean.
pub const OCEAN_POLICY_VERSION: u32 = 15;

// This remains 256 in doubled-area units, which is true Area(128). The
// independent min-area drop is Area(256). The existing code and golden fix
// these values and their output, but no source explains the factor of two.
const OCEAN_VW_AREA_2X: Area2x = RENDER_PX.squared_area_2x();

// Piece IDs are zero-based Vec indices, so they cannot reach u64::MAX.
// Keeping full fills identical across pieces preserves payload deduplication
// and long PMTiles runs in the world artifact.
pub(super) const FULL_FILL_FEATURE_ID: u64 = u64::MAX;

/// Everything this block selects - simplifier, tolerance, minimum area, the
/// zoom span - determines the durable ocean tile bytes `ocean-build` bakes
/// into the world artifact. Changing any of it, or the engines it dispatches
/// into (the pyramid descent, the integer polygon simplifiers, the overlay boolean
/// engine, the MVT encoder), requires bumping OCEAN_POLICY_VERSION: without
/// the bump every existing artifact keeps key-validating and silently serves
/// the pre-change geometry. The VW simplifier switch shipped exactly that way
/// and served DP-era coastline spikes world-wide for three days.
pub(super) fn ocean_params<'a, const G: u8>(
    grid: Grid<G>,
    zooms: PyramidZooms<G>,
    tile_filter: Option<&'a (dyn Fn(Cell<G>) -> bool + Sync)>,
) -> PyramidParams<'a, G> {
    PyramidParams {
        grid,
        zooms,
        policy: &OceanPolicy,
        pins: None,
        tile_filter,
        symbolic_fills: true,
    }
}

struct OceanPolicy;

impl PolygonPolicy for OceanPolicy {
    fn at(&self, _z: u8) -> ZoomPolicy {
        ZoomPolicy {
            simplify: Simplify::Vw {
                area_2x: OCEAN_VW_AREA_2X,
            },
            min_area: MIN_POLY_AREA_AREA,
            // Ocean deliberately runs the window DP pass in VW mode. It
            // used to follow implicitly from an unused DP tolerance of 16
            // exceeding WINDOW_DP_TOL; it is now stated.
            thin_window: true,
            convex_fast_path: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::polygon::Area;

    #[test]
    fn ocean_policy_is_pinned() {
        for z in 0..=14 {
            assert_eq!(
                OceanPolicy.at(z),
                ZoomPolicy {
                    simplify: Simplify::Vw {
                        area_2x: Area2x::new(256)
                    },
                    min_area: Area::from_u64(256),
                    thin_window: true,
                    convex_fast_path: true,
                }
            );
        }
    }
}
