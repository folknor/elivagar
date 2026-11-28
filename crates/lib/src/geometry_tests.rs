use super::{
    polygon::{area_sq_meters, point_in_polygon, signed_area},
    projection::{MAX_LATITUDE, MercBbox, Point, merc_y_to_lat, project, project_bbox, project_e7},
    surface::{point_on_surface, point_on_surface_with_holes},
    tiles::tiles_for_bbox,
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
    // Each edge is integrated exactly, so vertex density does not matter;
    // the exact check lives in test_area_sq_meters_matches_spherical_band.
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

/// Spherical area of a lat/lon rectangle: R^2 * dlambda * (sin phi2 - sin phi1).
fn spherical_band_m2(lat1: f64, lat2: f64, dlon: f64) -> f64 {
    let r = super::projection::EARTH_CIRCUMFERENCE / (2.0 * std::f64::consts::PI);
    r * r * dlon.to_radians() * (lat2.to_radians().sin() - lat1.to_radians().sin())
}

#[test]
fn test_area_sq_meters_matches_spherical_band() {
    // Unsplit four-vertex rectangle: the long vertical edges are the ones the
    // old midpoint rule got wrong.
    let ring = vec![
        project(55.0, 20.0),
        project(55.0, 30.0),
        project(80.0, 30.0),
        project(80.0, 20.0),
    ];
    let want = spherical_band_m2(55.0, 80.0, 10.0);
    let got = area_sq_meters(&ring);
    assert!((got - want).abs() / want < 1e-9, "got {got}, want {want}");
}

#[test]
fn test_area_sq_meters_invariant_under_world_shift() {
    // Nondegenerate ring with sloped edges spanning a wide latitude range.
    let ring = vec![
        project(-40.0, 170.0),
        project(10.0, 175.0),
        project(65.0, 160.0),
        project(30.0, 150.0),
    ];
    let base = area_sq_meters(&ring);
    for shift in [-1.0, 1.0, 2.0] {
        let shifted: Vec<Point> = ring.iter().map(|p| Point::new(p.x + shift, p.y)).collect();
        let got = area_sq_meters(&shifted);
        assert!(
            (got - base).abs() / base < 1e-9,
            "shift {shift}: {got} vs {base}"
        );
    }
}

#[test]
fn test_area_sq_meters_thin_triangle_tends_to_zero() {
    // A long, nearly vertical edge from 60S to 70N; the apex sits at the
    // Mercator midpoint of that edge, offset in x by eps. The true area is
    // proportional to eps and zero in the collinear limit.
    let a = project(-60.0, 10.0);
    let b = project(70.0, 10.001);
    let mid = Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
    let area = |eps: f64| area_sq_meters(&[a, b, Point::new(mid.x + eps, mid.y)]);
    assert!(
        area(0.0) < 100.0,
        "collinear limit should be ~0 m^2, got {}",
        area(0.0)
    );
    let big = area(1e-4);
    let small = area(1e-6);
    assert!(big > 0.0);
    let ratio = big / small;
    assert!(
        (ratio - 100.0).abs() < 1e-3,
        "area should scale with eps, ratio {ratio}"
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

// --- Point in polygon ---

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
