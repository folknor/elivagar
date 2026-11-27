use super::{
    clip::clip_linestring,
    polygon::{area_sq_meters, point_in_polygon, signed_area},
    projection::{
        MAX_LATITUDE, MercBbox, Point, merc_to_tile_px, merc_y_to_lat, project, project_bbox,
        project_e7,
    },
    simplify::{
        merc_bbox_is_subpixel, simplify, simplify_into, simplify_into_with_required,
        simplify_tolerance,
    },
    surface::{point_on_surface, point_on_surface_with_holes},
    tiles::{BUFFER_FRACTION, EXTENT, tiles_for_bbox},
};

const EPSILON: f64 = 1e-6;

fn approx_eq(a: f64, b: f64) -> bool {
    (a - b).abs() < EPSILON
}

// --- Projection tests ---

#[test]
fn test_project_origin() {
    let p = project(0.0, 0.0);
    assert!(approx_eq(p.x, 0.5), "x={}, expected 0.5", p.x);
    assert!(approx_eq(p.y, 0.5), "y={}, expected 0.5", p.y);
}

#[test]
fn test_project_copenhagen() {
    // Copenhagen: ~55.68°N, 12.57°E
    let p = project(55.68, 12.57);
    // x = (12.57 + 180) / 360 ≈ 0.53492
    assert!(approx_eq(p.x, 0.534_917), "x={}", p.x);
    // y should be < 0.5 (northern hemisphere)
    assert!(
        p.y < 0.5,
        "y={} should be < 0.5 for northern hemisphere",
        p.y
    );
    assert!(p.y > 0.0, "y={} should be > 0.0", p.y);
    // y = 0.5 - ln(tan(lat) + sec(lat)) / (2π) ≈ 0.3130
    assert!(approx_eq(p.y, 0.312_976), "y={}", p.y);
}

#[test]
fn test_project_e7() {
    // Copenhagen in e7: lat=556800000, lon=125700000
    let p = project_e7(556_800_000, 125_700_000);
    let p2 = project(55.68, 12.57);
    assert!(approx_eq(p.x, p2.x), "x: {} vs {}", p.x, p2.x);
    assert!(approx_eq(p.y, p2.y), "y: {} vs {}", p.y, p2.y);
}

#[test]
fn test_project_e7_lut_accuracy() {
    // Sweep 1° steps from -85° to +85°, verify LUT matches exact projection.
    for lat_deg in -85..=85 {
        #[allow(clippy::cast_possible_truncation)]
        let lat_e7 = (lat_deg as f64 * 1e7) as i32;
        let lut_p = project_e7(lat_e7, 0);
        let exact_p = project(lat_deg as f64, 0.0);
        assert!(
            (lut_p.y - exact_p.y).abs() < EPSILON,
            "LUT mismatch at lat={lat_deg}°: lut={}, exact={}, diff={}",
            lut_p.y,
            exact_p.y,
            (lut_p.y - exact_p.y).abs(),
        );
    }
}

#[test]
fn test_project_extreme_latitude_clamped() {
    // Beyond ±85.0511 should be clamped
    let p_north = project(90.0, 0.0);
    let p_max = project(MAX_LATITUDE, 0.0);
    assert!(
        approx_eq(p_north.y, p_max.y),
        "90° should clamp to same as {MAX_LATITUDE}°: {} vs {}",
        p_north.y,
        p_max.y,
    );
}

#[test]
fn test_merc_y_to_lat_roundtrip() {
    let lat = 55.68;
    let p = project(lat, 0.0);
    let recovered_lat = merc_y_to_lat(p.y);
    assert!(
        approx_eq(recovered_lat, lat),
        "roundtrip lat: {recovered_lat} vs {lat}",
    );
}

// --- Tile coordinate tests ---

#[test]
fn test_merc_to_tile_px_center() {
    // At zoom 0, the whole world is one tile [0,0].
    // Mercator (0.5, 0.5) → center of the tile → (2048, 2048)
    let (px, py) = merc_to_tile_px(&Point::new(0.5, 0.5), 0, 0, 0);
    assert_eq!(px, 2048);
    assert_eq!(py, 2048);
}

#[test]
fn test_merc_to_tile_px_origin() {
    // Mercator (0.0, 0.0) at zoom 0, tile (0,0) → (0, 0)
    let (px, py) = merc_to_tile_px(&Point::new(0.0, 0.0), 0, 0, 0);
    assert_eq!(px, 0);
    assert_eq!(py, 0);
}

// --- Simplification tests ---

#[test]
fn test_simplify_triangle_preserved() {
    let points = vec![
        Point::new(0.0, 0.0),
        Point::new(0.5, 1.0),
        Point::new(1.0, 0.0),
    ];
    let simplified = simplify(&points, 0.01);
    assert_eq!(
        simplified.len(),
        3,
        "triangle should be preserved with small tolerance"
    );
}

#[test]
fn test_simplify_triangle_collapsed() {
    let points = vec![
        Point::new(0.0, 0.0),
        Point::new(0.5, 0.001), // very close to the line
        Point::new(1.0, 0.0),
    ];
    let simplified = simplify(&points, 0.01);
    assert_eq!(
        simplified.len(),
        2,
        "near-collinear point should be removed"
    );
}

#[test]
fn test_simplify_two_points() {
    let points = vec![Point::new(0.0, 0.0), Point::new(1.0, 1.0)];
    let simplified = simplify(&points, 0.1);
    assert_eq!(simplified.len(), 2, "two-point line always preserved");
}

#[test]
fn test_simplify_preserves_endpoints() {
    let points = vec![
        Point::new(0.0, 0.0),
        Point::new(0.25, 0.0001),
        Point::new(0.5, 0.0001),
        Point::new(0.75, 0.0001),
        Point::new(1.0, 0.0),
    ];
    let simplified = simplify(&points, 0.01);
    assert!(approx_eq(simplified[0].x, 0.0), "first point preserved");
    assert!(
        approx_eq(simplified[simplified.len() - 1].x, 1.0),
        "last point preserved",
    );
}

#[test]
fn test_simplify_with_required_preserves_pinned_vertex() {
    let points = vec![
        Point::new(0.0, 0.0),
        Point::new(0.25, 0.0001),
        Point::new(0.5, 0.0001),
        Point::new(0.75, 0.0001),
        Point::new(1.0, 0.0),
    ];
    let mut keep = Vec::new();
    let mut out = Vec::new();
    simplify_into_with_required(&points, 0.01, &[2], &mut keep, &mut out);
    assert!(
        out.iter()
            .any(|p| approx_eq(p.x, 0.5) && approx_eq(p.y, 0.0001)),
        "required interior point should survive DP",
    );
}

#[test]
fn test_simplify_with_required_ignores_out_of_range_indices() {
    let points = vec![
        Point::new(0.0, 0.0),
        Point::new(0.5, 0.0),
        Point::new(1.0, 0.0),
    ];
    let mut keep = Vec::new();
    let mut out = Vec::new();
    simplify_into_with_required(&points, 0.01, &[999], &mut keep, &mut out);
    assert_eq!(out.len(), 2, "invalid required index must be ignored");
}

// --- Line clipping tests ---

#[test]
fn test_clip_line_crossing() {
    let rect = MercBbox::new(0.0, 0.0, 1.0, 1.0);
    let line = vec![Point::new(-0.5, 0.5), Point::new(1.5, 0.5)];
    let clipped = clip_linestring(&line, &rect);
    assert_eq!(clipped.len(), 1, "should produce one sub-line");
    let seg = &clipped[0];
    assert_eq!(seg.len(), 2);
    assert!(
        approx_eq(seg[0].x, 0.0),
        "entry at left edge: x={}",
        seg[0].x
    );
    assert!(
        approx_eq(seg[1].x, 1.0),
        "exit at right edge: x={}",
        seg[1].x
    );
}

#[test]
fn test_clip_line_fully_inside() {
    let rect = MercBbox::new(0.0, 0.0, 1.0, 1.0);
    let line = vec![Point::new(0.2, 0.2), Point::new(0.8, 0.8)];
    let clipped = clip_linestring(&line, &rect);
    assert_eq!(clipped.len(), 1);
    assert_eq!(clipped[0].len(), 2);
}

#[test]
fn test_clip_line_fully_outside() {
    let rect = MercBbox::new(0.0, 0.0, 1.0, 1.0);
    let line = vec![Point::new(2.0, 2.0), Point::new(3.0, 3.0)];
    let clipped = clip_linestring(&line, &rect);
    assert!(
        clipped.is_empty(),
        "line fully outside should produce no output"
    );
}

#[test]
fn test_clip_line_multiple_crossings() {
    // Line enters, exits, re-enters the box
    let rect = MercBbox::new(0.0, 0.0, 1.0, 1.0);
    let line = vec![
        Point::new(-0.5, 0.5),
        Point::new(0.5, 0.5),
        Point::new(1.5, 0.5),
        Point::new(2.5, 0.5), // outside
    ];
    let clipped = clip_linestring(&line, &rect);
    // The line enters at x=0, continues to x=0.5 (inside), then exits at x=1.0
    // The segment from 1.5 to 2.5 is fully outside
    assert_eq!(clipped.len(), 1, "should produce one contiguous sub-line");
}

// --- Ring area tests ---

#[test]
fn test_signed_area_unit_square() {
    // CCW unit square has area +0.5 * ... = +1.0
    let ring = vec![
        Point::new(0.0, 0.0),
        Point::new(1.0, 0.0),
        Point::new(1.0, 1.0),
        Point::new(0.0, 1.0),
    ];
    let area = signed_area(&ring);
    assert!(
        approx_eq(area, 1.0),
        "unit square area: {area}, expected 1.0"
    );
}

// --- Tile intersection tests ---

fn bbox(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> MercBbox {
    MercBbox {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

#[test]
fn a_bbox_beyond_the_world_covers_no_tile() {
    // A far copy of a many-times-unwrapped way, and a NaN bound.
    assert!(tiles_for_bbox(&bbox(3.2, 0.4, 3.3, 0.5), 10).is_empty());
    assert!(tiles_for_bbox(&bbox(-0.3, 0.4, -0.2, 0.5), 10).is_empty());
    assert!(tiles_for_bbox(&bbox(f64::NAN, 0.4, 0.5, 0.5), 10).is_empty());
    assert!(!crate::geometry::tiles::is_single_tile(
        &bbox(3.2, 0.4, 3.3, 0.5),
        10
    ));
}

#[test]
fn the_world_edge_and_the_polar_sliver_still_land_on_edge_tiles() {
    // lon 180 and the projected latitude clamp overshoot by ~7.1e-9.
    assert_eq!(tiles_for_bbox(&bbox(1.0, 0.5, 1.0, 0.5), 3), vec![(7, 4)]);
    assert_eq!(
        tiles_for_bbox(&bbox(0.5, -7.1e-9, 0.5, -7.1e-9), 3),
        vec![(4, 0)]
    );
    assert_eq!(
        tiles_for_bbox(&bbox(0.5, 1.0 + 7.1e-9, 0.5, 1.0 + 7.1e-9), 3),
        vec![(4, 7)]
    );
}

#[test]
fn a_bbox_reaching_past_the_edge_is_never_single_tile() {
    use crate::geometry::tiles::is_single_tile;
    // Clamped, both ends land on tile 0 at z0; unclamped they do not.
    assert!(!is_single_tile(&bbox(0.9, 0.4, 1.1, 0.5), 0));
    assert!(!is_single_tile(&bbox(1.0, 0.4, 5.0, 0.5), 3));
    assert!(is_single_tile(&bbox(0.9, 0.4, 0.95, 0.5), 0));
}

#[test]
fn test_tiles_for_bbox_zoom_0() {
    let bbox = MercBbox {
        min_x: 0.0,
        min_y: 0.0,
        max_x: 1.0,
        max_y: 1.0,
    };
    let tiles = tiles_for_bbox(&bbox, 0);
    assert_eq!(tiles.len(), 1);
    assert_eq!(tiles[0], (0, 0));
}

#[test]
fn test_tiles_for_bbox_zoom_1() {
    // Whole world at zoom 1 → 4 tiles
    let bbox = MercBbox {
        min_x: 0.0,
        min_y: 0.0,
        max_x: 0.999,
        max_y: 0.999,
    };
    let tiles = tiles_for_bbox(&bbox, 1);
    assert_eq!(tiles.len(), 4);
    assert!(tiles.contains(&(0, 0)));
    assert!(tiles.contains(&(1, 0)));
    assert!(tiles.contains(&(0, 1)));
    assert!(tiles.contains(&(1, 1)));
}

#[test]
fn test_tiles_for_bbox_single_tile() {
    // A small bbox in the upper-left quadrant at zoom 1
    let bbox = MercBbox {
        min_x: 0.1,
        min_y: 0.1,
        max_x: 0.4,
        max_y: 0.4,
    };
    let tiles = tiles_for_bbox(&bbox, 1);
    assert_eq!(tiles.len(), 1);
    assert_eq!(tiles[0], (0, 0));
}

#[test]
fn test_tiles_for_bbox_copenhagen() {
    // Copenhagen at zoom 10
    let bbox = project_bbox(55.6, 12.5, 55.7, 12.6);
    let tiles = tiles_for_bbox(&bbox, 10);
    assert!(
        !tiles.is_empty(),
        "Copenhagen should intersect at least one tile"
    );
    // At zoom 10 it should be a small number of tiles
    assert!(
        tiles.len() <= 4,
        "should be a small number of tiles: {}",
        tiles.len()
    );
}

// --- Area tests ---

#[test]
fn test_area_sq_meters_equator() {
    // A 1-degree × 1-degree box at the equator ≈ 111km × 111km ≈ 12321 km²
    let sw = project(0.0, 0.0);
    let se = project(0.0, 1.0);
    let ne = project(1.0, 1.0);
    let nw = project(1.0, 0.0);
    let ring = vec![sw, se, ne, nw];
    let area = area_sq_meters(&ring);
    let area_km2 = area / 1e6;
    // Should be roughly 12,000 km² (not exact due to Mercator approximation)
    assert!(
        area_km2 > 10_000.0 && area_km2 < 15_000.0,
        "1°×1° at equator ≈ 12,000 km², got {area_km2:.0} km²",
    );
}

#[test]
fn test_area_sq_meters_high_latitude() {
    // A 1° × 1° box at 70°N. At 70°N, 1° longitude ≈ 38 km, 1° latitude ≈ 111 km.
    // Expected area ≈ 38 × 111 ≈ 4,218 km².
    let sw = project(70.0, 10.0);
    let se = project(70.0, 11.0);
    let ne = project(71.0, 11.0);
    let nw = project(71.0, 10.0);
    let ring = vec![sw, se, ne, nw];
    let area_km2 = area_sq_meters(&ring) / 1e6;
    assert!(
        area_km2 > 3_500.0 && area_km2 < 5_000.0,
        "1°×1° at 70°N ≈ 4,200 km², got {area_km2:.0} km²",
    );
}

#[test]
fn test_area_sq_meters_wide_latitude_span() {
    // A 10° longitude × 25° latitude box from 55°N to 80°N with vertices
    // at every degree of latitude - simulating a real OSM polygon boundary.
    //
    // Reference area via spherical integration:
    //   A = R² × Δλ × ∫cos(φ)dφ = (C/2π)² × (10°×π/180) × [sin(80°)-sin(55°)]
    //   ≈ 1,175,000 km²
    //
    // With dense vertices, each edge spans ~1° of latitude, so the per-edge
    // midpoint cos² correction is accurate.
    let mut ring = Vec::new();
    // Bottom edge: 55°N, west to east
    ring.push(project(55.0, 20.0));
    ring.push(project(55.0, 30.0));
    // Right edge: 30°E, ascending each degree
    for lat in 56..=80 {
        ring.push(project(lat as f64, 30.0));
    }
    // Top edge: 80°N, east to west
    ring.push(project(80.0, 20.0));
    // Left edge: 20°E, descending each degree
    for lat in (55..80).rev() {
        ring.push(project(lat as f64, 20.0));
    }

    let area_km2 = area_sq_meters(&ring) / 1e6;
    // Allow ±5% from the spherical reference value.
    assert!(
        area_km2 > 1_115_000.0 && area_km2 < 1_235_000.0,
        "10°×25° at 55-80°N ≈ 1,175,000 km², got {area_km2:.0} km²",
    );
}

// --- Point on surface tests ---

#[test]
fn test_point_on_surface_square() {
    let ring = vec![
        Point::new(0.0, 0.0),
        Point::new(1.0, 0.0),
        Point::new(1.0, 1.0),
        Point::new(0.0, 1.0),
    ];
    let p = point_on_surface(&ring).expect("should find a point");
    assert!(p.x > 0.0 && p.x < 1.0, "x={} should be inside", p.x);
    assert!(p.y > 0.0 && p.y < 1.0, "y={} should be inside", p.y);
}

#[test]
fn test_point_on_surface_degenerate() {
    // Too few points
    let ring = vec![Point::new(0.0, 0.0), Point::new(1.0, 0.0)];
    assert!(point_on_surface(&ring).is_none());
}

#[test]
fn test_point_on_surface_with_holes_avoids_hole() {
    let outer = vec![
        Point::new(0.0, 0.0),
        Point::new(10.0, 0.0),
        Point::new(10.0, 10.0),
        Point::new(0.0, 10.0),
    ];
    let hole = vec![
        Point::new(2.0, 2.0),
        Point::new(8.0, 2.0),
        Point::new(8.0, 8.0),
        Point::new(2.0, 8.0),
    ];
    let p = point_on_surface_with_holes(&outer, std::slice::from_ref(&hole))
        .expect("should find a point");
    assert!(point_in_polygon(&p, &outer));
    assert!(!point_in_polygon(&p, &hole));
}

#[test]
fn test_point_on_surface_with_holes_multiple_holes() {
    let outer = vec![
        Point::new(0.0, 0.0),
        Point::new(10.0, 0.0),
        Point::new(10.0, 10.0),
        Point::new(0.0, 10.0),
    ];
    let hole_a = vec![
        Point::new(1.0, 1.0),
        Point::new(4.5, 1.0),
        Point::new(4.5, 6.0),
        Point::new(1.0, 6.0),
    ];
    let hole_b = vec![
        Point::new(5.5, 4.0),
        Point::new(9.0, 4.0),
        Point::new(9.0, 9.0),
        Point::new(5.5, 9.0),
    ];
    let inners = vec![hole_a.clone(), hole_b.clone()];

    let p = point_on_surface_with_holes(&outer, &inners).expect("should find a point");
    assert!(point_in_polygon(&p, &outer));
    assert!(!point_in_polygon(&p, &hole_a));
    assert!(!point_in_polygon(&p, &hole_b));
}

#[test]
fn test_point_on_surface_with_holes_adjacent_holes() {
    let outer = vec![
        Point::new(0.0, 0.0),
        Point::new(10.0, 0.0),
        Point::new(10.0, 10.0),
        Point::new(0.0, 10.0),
    ];
    // Two holes sharing an edge at x=5.0 (adjacent, no gap).
    let left_hole = vec![
        Point::new(2.0, 2.0),
        Point::new(5.0, 2.0),
        Point::new(5.0, 8.0),
        Point::new(2.0, 8.0),
    ];
    let right_hole = vec![
        Point::new(5.0, 2.0),
        Point::new(8.0, 2.0),
        Point::new(8.0, 8.0),
        Point::new(5.0, 8.0),
    ];
    let inners = vec![left_hole.clone(), right_hole.clone()];

    let p = point_on_surface_with_holes(&outer, &inners).expect("should find a point");
    assert!(point_in_polygon(&p, &outer));
    assert!(!point_in_polygon(&p, &left_hole));
    assert!(!point_in_polygon(&p, &right_hole));
}

#[test]
fn test_point_on_surface_with_holes_fallback_inside_hole_returns_none() {
    let outer = vec![
        Point::new(0.0, 0.0),
        Point::new(10.0, 0.0),
        Point::new(10.0, 10.0),
        Point::new(0.0, 10.0),
    ];
    // Deliberately degenerate for robustness testing: hole equals outer ring.
    // All scan candidates are removed and fallback center lies inside the hole.
    let hole = outer.clone();
    let inners = vec![hole];
    assert!(point_on_surface_with_holes(&outer, &inners).is_none());
}

// --- Buffered tile rectangle ---

#[test]
fn test_clip_rect_for_tile() {
    let rect = MercBbox::buffered_tile(0, 0, 1, 0.0);
    assert!(approx_eq(rect.min_x, 0.0), "min_x={}", rect.min_x);
    assert!(approx_eq(rect.min_y, 0.0), "min_y={}", rect.min_y);
    assert!(approx_eq(rect.max_x, 0.5), "max_x={}", rect.max_x);
    assert!(approx_eq(rect.max_y, 0.5), "max_y={}", rect.max_y);
}

#[test]
fn test_clip_rect_for_tile_with_buffer() {
    let rect = MercBbox::buffered_tile(0, 0, 1, 0.1);
    // Buffer extends by 0.1 * 0.5 = 0.05 on each side
    assert!(
        rect.min_x < 0.0,
        "buffered min_x={} should be < 0",
        rect.min_x
    );
    assert!(
        rect.max_x > 0.5,
        "buffered max_x={} should be > 0.5",
        rect.max_x
    );
}

// --- Simplification tolerance ---

#[test]
fn test_simplify_tolerance_decreases_with_zoom() {
    let tol_0 = simplify_tolerance(0);
    let tol_10 = simplify_tolerance(10);
    assert!(
        tol_0 > tol_10,
        "tolerance at z0 ({tol_0}) should be > z10 ({tol_10})",
    );
}

// --- Pre-DP subpixel check ---

#[test]
fn test_merc_bbox_subpixel_tiny_feature() {
    // A feature smaller than 1 pixel at z10 should be subpixel.
    // 1 pixel at z10 = 1 / (256 × 1024) ≈ 3.8e-6 Mercator units.
    let pixel_z10 = 1.0 / (256.0 * 1024.0);
    let tiny = vec![
        Point::new(0.5, 0.5),
        Point::new(0.5 + pixel_z10 * 0.1, 0.5 + pixel_z10 * 0.1),
    ];
    assert!(merc_bbox_is_subpixel(&tiny, 10));
    // Same feature should NOT be subpixel at z14 (pixel is 16× smaller).
    assert!(!merc_bbox_is_subpixel(&tiny, 14));
}

#[test]
fn test_merc_bbox_subpixel_large_feature() {
    // A feature spanning 0.01 Mercator units is visible at all zooms.
    let large = vec![Point::new(0.5, 0.5), Point::new(0.51, 0.51)];
    for z in 0..=14 {
        assert!(!merc_bbox_is_subpixel(&large, z));
    }
}

// ---------------------------------------------------------------------------
// Buffer constant regression tests (tile seam fix 2026-03-06)
// ---------------------------------------------------------------------------

#[test]
fn buffer_fraction_is_8_rendered_pixels() {
    // BUFFER_FRACTION must be 8 rendered pixels / 256 pixels per tile = 0.03125.
    // A previous bug had 8.0 / 4096.0 (= 0.001953125), which is 8 *extent units*
    // - only 0.5 rendered pixels - causing visible tile seams everywhere.
    assert!((BUFFER_FRACTION - 8.0 / 256.0).abs() < f64::EPSILON);
    assert!((BUFFER_FRACTION - 0.03125).abs() < f64::EPSILON);
}

#[test]
fn buffer_fraction_produces_128_extent_unit_buffer() {
    // 8 rendered pixels × 16 extent units per pixel = 128 extent units of buffer.
    // This is the standard MVT buffer size used by Planetiler, Tippecanoe, etc.
    let buffer_extent_units = BUFFER_FRACTION * EXTENT;
    assert!((buffer_extent_units - 128.0).abs() < f64::EPSILON);
}

#[test]
fn clip_rect_for_tile_extends_by_buffer() {
    // At z=1, each tile spans 0.5 in Mercator space.
    // Buffer = BUFFER_FRACTION / 2^1 = 0.03125 / 2 = 0.015625.
    let clip = MercBbox::buffered_tile(0, 0, 1, BUFFER_FRACTION);
    let buf = BUFFER_FRACTION / 2.0;
    let eps = 1e-12;
    assert!((clip.min_x - (-buf)).abs() < eps);
    assert!((clip.min_y - (-buf)).abs() < eps);
    assert!((clip.max_x - (0.5 + buf)).abs() < eps);
    assert!((clip.max_y - (0.5 + buf)).abs() < eps);
}

// ---------------------------------------------------------------------------
// Shared-edge simplification regression cases
// ---------------------------------------------------------------------------
//
// The first case checks endpoint pinning on adjacent polygon rings. The second
// checks that an isolated shared coordinate sequence simplifies identically
// in forward and reverse order.

/// Build two adjacent polygon rings sharing a wiggly edge, simplify each
/// independently, then check that required shared-edge endpoints stay pinned.
#[test]
fn shared_edge_pinning_preserves_endpoints() {
    // Shared edge: a wiggly vertical boundary with 20 intermediate vertices
    // between (0.5, 0.3) and (0.5, 0.7). The wiggle is small enough that DP
    // at z6 tolerance removes some vertices, but large enough that DP at z10
    // keeps most of them.
    let n_shared = 22; // including endpoints
    let mut shared_pts: Vec<Point> = Vec::with_capacity(n_shared);
    for i in 0..n_shared {
        let t = i as f64 / (n_shared - 1) as f64;
        let y = 0.3 + 0.4 * t;
        // Wiggle: ±0.0003 sinusoidal perturbation (sub-pixel at z6, visible at z10)
        let x = 0.5 + 0.0003 * (i as f64 * 1.7).sin();
        shared_pts.push(Point { x, y });
    }

    // Polygon A: left side. Ring goes: bottom-left corners → shared edge (forward) → close.
    let mut ring_a: Vec<Point> = Vec::new();
    ring_a.push(Point { x: 0.3, y: 0.3 });
    ring_a.push(Point { x: 0.3, y: 0.7 });
    // Extra vertex on the non-shared part (affects DP recursion depth)
    ring_a.push(Point { x: 0.35, y: 0.71 });
    // Shared edge: bottom to top (forward)
    for &p in &shared_pts {
        ring_a.push(p);
    }

    // Polygon B: right side. Ring goes: shared edge (reversed) → right corners → close.
    let mut ring_b: Vec<Point> = Vec::new();
    // Shared edge: top to bottom (reversed)
    for &p in shared_pts.iter().rev() {
        ring_b.push(p);
    }
    // Non-shared right side with different extra vertices
    ring_b.push(Point { x: 0.7, y: 0.3 });
    ring_b.push(Point { x: 0.72, y: 0.5 });
    ring_b.push(Point { x: 0.7, y: 0.7 });

    // Find the shared segment indices in each ring.
    let shared_start_a = 3; // index of shared_pts[0] in ring_a
    let shared_end_a = shared_start_a + n_shared - 1; // index of shared_pts[last]
    let shared_start_b = 0; // index of shared_pts[last] in ring_b (reversed)
    let shared_end_b = n_shared - 1; // index of shared_pts[0] in ring_b

    let tol = simplify_tolerance(6);
    let mut keep_a = Vec::new();
    let mut keep_b = Vec::new();
    let mut out_a = Vec::new();
    let mut out_b = Vec::new();

    // --- Unpinned simplification (standard DP) ---
    simplify_into(&ring_a, tol, &mut keep_a, &mut out_a);
    simplify_into(&ring_b, tol, &mut keep_b, &mut out_b);

    // Extract the shared-edge vertices from each simplified result.
    // Ring A's shared segment runs forward; ring B's runs reversed.
    // The unpinned case MAY diverge (different vertex counts or positions)
    // because DP recursion is influenced by the non-shared polygon context.
    // We don't assert divergence (it's not guaranteed for all inputs), but
    // we do verify that the pinned case always agrees.

    // --- Pinned simplification (shared-edge endpoints pinned) ---
    let required_a: Vec<usize> = vec![shared_start_a, shared_end_a];
    let required_b: Vec<usize> = vec![shared_start_b, shared_end_b];

    simplify_into_with_required(&ring_a, tol, &required_a, &mut keep_a, &mut out_a);
    simplify_into_with_required(&ring_b, tol, &required_b, &mut keep_b, &mut out_b);

    let pinned_shared_a: Vec<Point> = out_a
        .iter()
        .filter(|p| p.x > 0.49 && p.x < 0.51 && p.y >= 0.29 && p.y <= 0.71)
        .copied()
        .collect();
    let pinned_shared_b: Vec<Point> = out_b
        .iter()
        .filter(|p| p.x > 0.49 && p.x < 0.51 && p.y >= 0.29 && p.y <= 0.71)
        .rev()
        .copied()
        .collect();

    // This fixture checks endpoint preservation only. It does not assert that
    // the simplified shared-edge interiors match.

    // Verify endpoints are preserved (pinning works).
    assert!(
        pinned_shared_a.len() >= 2,
        "pinned shared A must have at least endpoints"
    );
    assert!(
        pinned_shared_b.len() >= 2,
        "pinned shared B must have at least endpoints"
    );
    let eps = 1e-10;
    assert!(
        (pinned_shared_a[0].y - 0.3).abs() < eps,
        "A start endpoint preserved"
    );
    assert!(
        (pinned_shared_a.last().unwrap().y - 0.7).abs() < eps,
        "A end endpoint preserved"
    );
    assert!(
        (pinned_shared_b[0].y - 0.3).abs() < eps,
        "B start endpoint preserved (reversed)"
    );
    assert!(
        (pinned_shared_b.last().unwrap().y - 0.7).abs() < eps,
        "B end endpoint preserved (reversed)"
    );
}

/// Simplifying the same isolated coordinate sequence in either direction
/// produces matching output after reversing one result.
#[test]
fn isolated_shared_segment_simplification_is_identical() {
    // Build a shared edge: a mostly-straight vertical line with sub-tolerance
    // wiggles that DP should remove. The wiggle must be smaller than tol so
    // that intermediate points are within tolerance of the start-end line.
    let n = 50;
    let tol = simplify_tolerance(8); // ~1.5e-5

    let mut shared: Vec<Point> = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / (n - 1) as f64;
        let y = 0.3 + 0.4 * t;
        // Wiggle amplitude = tol * 0.3 (sub-tolerance, so DP removes these).
        // Mix of frequencies so some segments have larger deviation than others.
        let wiggle = tol * 0.3 * ((i as f64 * 2.3).sin() + (i as f64 * 0.7).cos() * 0.5);
        let x = 0.5 + wiggle;
        shared.push(Point { x, y });
    }
    let shared_rev: Vec<Point> = shared.iter().rev().copied().collect();

    let mut keep = Vec::new();
    let mut out_fwd = Vec::new();
    let mut out_rev = Vec::new();

    // Simplify forward and reversed - same segment, same tolerance.
    simplify_into(&shared, tol, &mut keep, &mut out_fwd);
    simplify_into(&shared_rev, tol, &mut keep, &mut out_rev);

    // Reverse the reversed result to compare.
    out_rev.reverse();

    // Must be identical: same points, same tolerance, DP is deterministic.
    assert_eq!(
        out_fwd.len(),
        out_rev.len(),
        "isolated shared segment simplified forward ({}) vs reversed ({}) must have same vertex count",
        out_fwd.len(),
        out_rev.len()
    );
    for (i, (a, b)) in out_fwd.iter().zip(out_rev.iter()).enumerate() {
        assert!(
            (a.x - b.x).abs() < 1e-15 && (a.y - b.y).abs() < 1e-15,
            "vertex {i} diverged: fwd=({}, {}) rev=({}, {})",
            a.x,
            a.y,
            b.x,
            b.y
        );
    }

    // Sanity: DP actually removed some vertices.
    assert!(
        out_fwd.len() < n,
        "DP should have simplified: {} vertices in, {} out",
        n,
        out_fwd.len()
    );
}
fn unit_square() -> Vec<Point> {
    vec![
        Point { x: 0.0, y: 0.0 },
        Point { x: 1.0, y: 0.0 },
        Point { x: 1.0, y: 1.0 },
        Point { x: 0.0, y: 1.0 },
    ]
}

#[test]
fn pip_inside_square() {
    assert!(point_in_polygon(&Point::new(0.5, 0.5), &unit_square()));
}

#[test]
fn pip_outside_square() {
    assert!(!point_in_polygon(&Point::new(2.0, 0.5), &unit_square()));
}

#[test]
fn pip_on_edge() {
    // Edge behavior is implementation-defined for ray-casting;
    // just verify it does not panic.
    let _ = point_in_polygon(&Point::new(0.5, 0.0), &unit_square());
}

#[test]
fn pip_inside_triangle() {
    let tri = vec![
        Point { x: 0.0, y: 0.0 },
        Point { x: 4.0, y: 0.0 },
        Point { x: 2.0, y: 3.0 },
    ];
    assert!(point_in_polygon(&Point::new(2.0, 1.0), &tri));
}

#[test]
fn pip_outside_triangle() {
    let tri = vec![
        Point { x: 0.0, y: 0.0 },
        Point { x: 4.0, y: 0.0 },
        Point { x: 2.0, y: 3.0 },
    ];
    assert!(!point_in_polygon(&Point::new(0.0, 3.0), &tri));
}

#[test]
fn pip_degenerate() {
    // Fewer than 3 points should return false
    assert!(!point_in_polygon(&Point::new(0.0, 0.0), &[]));
    assert!(!point_in_polygon(
        &Point::new(0.0, 0.0),
        &[Point { x: 0.0, y: 0.0 }]
    ));
    assert!(!point_in_polygon(
        &Point::new(0.0, 0.0),
        &[Point { x: 0.0, y: 0.0 }, Point { x: 1.0, y: 1.0 }],
    ));
}

#[test]
fn pip_concave() {
    // An L-shaped (concave) polygon:
    //
    //   (0,0)---(2,0)
    //     |        |
    //   (0,2)---(1,2)
    //            |
    //   (0,3)---(1,3)   <-- not connected; full shape below
    //
    // Vertices (counter-clockwise on a math-y axis):
    //   (0,0) (2,0) (2,1) (1,1) (1,3) (0,3)
    let l_shape = vec![
        Point { x: 0.0, y: 0.0 },
        Point { x: 2.0, y: 0.0 },
        Point { x: 2.0, y: 1.0 },
        Point { x: 1.0, y: 1.0 },
        Point { x: 1.0, y: 3.0 },
        Point { x: 0.0, y: 3.0 },
    ];

    // Inside the body of the L
    assert!(point_in_polygon(&Point::new(0.5, 0.5), &l_shape));
    assert!(point_in_polygon(&Point::new(0.5, 2.0), &l_shape));

    // Inside the concavity (the cut-out region) - should be false
    assert!(!point_in_polygon(&Point::new(1.5, 2.0), &l_shape));
}
