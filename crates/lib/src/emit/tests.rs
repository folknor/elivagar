use super::*;
use crate::multipolygon::WayRole;
use crate::shortbread::{Attr, AttrValue};
use crate::test_support::decode_to_layer;
use smallvec::smallvec;
use std::borrow::Cow;

fn zxy(tile_id: TileId) -> (u8, u32, u32) {
    tile_id.coord()
}

#[test]
fn relation_shared_vertex_keys_detects_shared_closed_way_vertices() {
    let member_ways = vec![
        MemberWay {
            role: WayRole::Outer,
            coords: vec![
                Point { x: 0.0, y: 0.0 },
                Point { x: 1.0, y: 0.0 },
                Point { x: 1.0, y: 1.0 },
                Point { x: 0.0, y: 1.0 },
                Point { x: 0.0, y: 0.0 },
            ],
        },
        MemberWay {
            role: WayRole::Outer,
            coords: vec![
                Point { x: 1.0, y: 0.0 },
                Point { x: 2.0, y: 0.0 },
                Point { x: 2.0, y: 1.0 },
                Point { x: 1.0, y: 1.0 },
                Point { x: 1.0, y: 0.0 },
            ],
        },
    ];
    let keys = relation_shared_vertex_keys(&member_ways);
    assert!(keys.contains(&merc_point_key(&Point { x: 1.0, y: 0.0 })));
    assert!(keys.contains(&merc_point_key(&Point { x: 1.0, y: 1.0 })));
    assert_eq!(keys.len(), 2);
}

#[test]
fn relation_shared_vertex_keys_quantization_near_equal_points_share_key() {
    let base = Point {
        x: 0.500_000_000_000,
        y: 0.2,
    };
    let near = Point {
        x: 0.500_000_000_000_4,
        y: 0.2,
    }; // +0.4e-12
    assert_eq!(
        merc_point_key(&base),
        merc_point_key(&near),
        "near-equal points should quantize to same key"
    );

    let member_ways = vec![
        MemberWay {
            role: WayRole::Outer,
            coords: vec![
                Point { x: 0.1, y: 0.1 },
                base,
                Point { x: 0.1, y: 0.3 },
                Point { x: 0.1, y: 0.1 },
            ],
        },
        MemberWay {
            role: WayRole::Outer,
            coords: vec![
                Point { x: 0.9, y: 0.1 },
                near,
                Point { x: 0.9, y: 0.3 },
                Point { x: 0.9, y: 0.1 },
            ],
        },
    ];
    let keys = relation_shared_vertex_keys(&member_ways);
    assert!(
        keys.contains(&merc_point_key(&base)),
        "shared key should include quantized near-equal vertex"
    );
    assert_eq!(keys.len(), 1);
}

#[test]
fn relation_shared_vertex_keys_quantization_boundary_distinguishes_points() {
    let base = Point {
        x: 0.500_000_000_000,
        y: 0.2,
    };
    let far = Point {
        x: 0.500_000_000_000_6,
        y: 0.2,
    }; // +0.6e-12
    assert_ne!(
        merc_point_key(&base),
        merc_point_key(&far),
        "points beyond rounding half-step should quantize differently"
    );

    let member_ways = vec![
        MemberWay {
            role: WayRole::Outer,
            coords: vec![
                Point { x: 0.1, y: 0.1 },
                base,
                Point { x: 0.1, y: 0.3 },
                Point { x: 0.1, y: 0.1 },
            ],
        },
        MemberWay {
            role: WayRole::Outer,
            coords: vec![
                Point { x: 0.9, y: 0.1 },
                far,
                Point { x: 0.9, y: 0.3 },
                Point { x: 0.9, y: 0.1 },
            ],
        },
    ];
    let keys = relation_shared_vertex_keys(&member_ways);
    assert!(
        !keys.contains(&merc_point_key(&base)),
        "non-shared quantized vertex should not be marked shared"
    );
    assert!(
        !keys.contains(&merc_point_key(&far)),
        "non-shared quantized vertex should not be marked shared"
    );
    assert!(keys.is_empty());
}

#[test]
fn unwrap_antimeridian_path_keeps_crossing_segment_local() {
    let mut pts = vec![Point { x: 0.995, y: 0.4 }, Point { x: 0.005, y: 0.4 }];
    let changed = unwrap_antimeridian_path(&mut pts, false);
    assert!(changed);
    assert!(pts[1].x > 1.0, "second point should unwrap across +1 seam");
    assert!(
        (pts[1].x - pts[0].x).abs() < 0.05,
        "segment should stay short after unwrapping"
    );
}

#[test]
fn antimeridian_shifts_for_bbox_returns_wrap_shifts() {
    let bbox = MercBbox {
        min_x: 0.99,
        min_y: 0.1,
        max_x: 1.01,
        max_y: 0.2,
    };
    let shifts = antimeridian_shifts_for_bbox(&bbox);
    assert_eq!(shifts.len(), 2);
    assert!(shifts.contains(&0.0));
    assert!(shifts.contains(&-1.0));
}

#[test]
fn antimeridian_wrapped_line_emits_both_seam_tiles_without_duplicates() {
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let coords = vec![Point { x: 0.995, y: 0.25 }, Point { x: 1.005, y: 0.25 }];
    let bbox = merc_bbox(&coords);
    let mut records = Vec::new();
    let mut scratch = LineEmitScratch::new();
    for shift in antimeridian_shifts_for_bbox(&bbox) {
        if shift == 0.0 {
            let _ = emit_line_feature(
                7001,
                &coords,
                &[],
                false,
                &m,
                1,
                1,
                &mut records,
                &mut scratch,
            );
        } else {
            let shifted: Vec<Point> = coords
                .iter()
                .map(|p| Point {
                    x: p.x + shift,
                    y: p.y,
                })
                .collect();
            let _ = emit_line_feature(
                7001,
                &shifted,
                &[],
                false,
                &m,
                1,
                1,
                &mut records,
                &mut scratch,
            );
        }
    }

    let mut counts = std::collections::BTreeMap::new();
    for rec in &records {
        let tile_id = rec.key.tile();
        *counts.entry(tile_id).or_insert(0usize) += 1;
    }

    let left = TileId::at(1, 0, 0);
    let right = TileId::at(1, 1, 0);
    assert_eq!(
        counts.len(),
        2,
        "seam-crossing line should hit exactly two z1 seam tiles"
    );
    assert_eq!(counts.get(&left), Some(&1));
    assert_eq!(counts.get(&right), Some(&1));
}

#[test]
fn antimeridian_wrapped_polygon_emits_both_seam_tiles_without_duplicates() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let coords = vec![
        Point { x: 0.995, y: 0.24 },
        Point { x: 1.005, y: 0.24 },
        Point { x: 1.005, y: 0.26 },
        Point { x: 0.995, y: 0.26 },
        Point { x: 0.995, y: 0.24 },
    ];
    let bbox = merc_bbox(&coords);
    let mut records = Vec::new();
    let mut scratch = PolygonEmitScratch::new();
    for shift in antimeridian_shifts_for_bbox(&bbox) {
        if shift == 0.0 {
            let _ = emit_polygon_feature(
                7002,
                &coords,
                &[],
                &m,
                1,
                1,
                &mut records,
                &mut scratch,
                None,
                1.0,
            )
            .expect("emit geometry");
        } else {
            let shifted: Vec<Point> = coords
                .iter()
                .map(|p| Point {
                    x: p.x + shift,
                    y: p.y,
                })
                .collect();
            let _ = emit_polygon_feature(
                7002,
                &shifted,
                &[],
                &m,
                1,
                1,
                &mut records,
                &mut scratch,
                None,
                1.0,
            )
            .expect("emit geometry");
        }
    }

    let mut counts = std::collections::BTreeMap::new();
    for rec in &records {
        let tile_id = rec.key.tile();
        *counts.entry(tile_id).or_insert(0usize) += 1;
    }

    let left = TileId::at(1, 0, 0);
    let right = TileId::at(1, 1, 0);
    assert_eq!(
        counts.len(),
        2,
        "seam-crossing polygon should hit exactly two z1 seam tiles"
    );
    assert_eq!(counts.get(&left), Some(&1));
    assert_eq!(counts.get(&right), Some(&1));
}

#[test]
fn antimeridian_wrapped_multipolygon_emits_both_seam_tiles_without_duplicates() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let outer = vec![
        Point { x: 0.995, y: 0.24 },
        Point { x: 1.005, y: 0.24 },
        Point { x: 1.005, y: 0.26 },
        Point { x: 0.995, y: 0.26 },
        Point { x: 0.995, y: 0.24 },
    ];
    let inners: Vec<Vec<Point>> = Vec::new();
    let bbox = merc_bbox(&outer);
    let mut records = Vec::new();
    let mut emit_scratch = MultipolygonEmitScratch::new();
    for shift in antimeridian_shifts_for_bbox(&bbox) {
        if shift == 0.0 {
            let _ = emit_multipolygon_feature(
                7003,
                &outer,
                &inners,
                None,
                &m,
                1,
                1,
                &mut records,
                &mut emit_scratch,
                None,
                1.0,
            )
            .expect("emit geometry");
        } else {
            let outer_shifted: Vec<Point> = outer
                .iter()
                .map(|p| Point {
                    x: p.x + shift,
                    y: p.y,
                })
                .collect();
            let _ = emit_multipolygon_feature(
                7003,
                &outer_shifted,
                &inners,
                None,
                &m,
                1,
                1,
                &mut records,
                &mut emit_scratch,
                None,
                1.0,
            )
            .expect("emit geometry");
        }
    }

    let mut counts = std::collections::BTreeMap::new();
    for rec in &records {
        let tile_id = rec.key.tile();
        *counts.entry(tile_id).or_insert(0usize) += 1;
    }

    let left = TileId::at(1, 0, 0);
    let right = TileId::at(1, 1, 0);
    assert_eq!(
        counts.len(),
        2,
        "seam-crossing multipolygon should hit exactly two z1 seam tiles"
    );
    assert_eq!(counts.get(&left), Some(&1));
    assert_eq!(counts.get(&right), Some(&1));
}

fn test_layer_match(layer: Layer, geom_expect: GeomExpect) -> LayerMatch {
    LayerMatch {
        layer,
        min_zoom: 0,
        geom_expect,
        paint_rank: 0,
        attrs: smallvec![Attr::for_test(
            "kind",
            AttrValue::Str(Cow::Borrowed("water")),
            0
        )],
    }
}

/// Decode the sort key fields from a SortRecord.
fn decode_key(rec: &SortRecord) -> (TileId, Layer) {
    let layer = rec.key.layer().expect("minted keys name a layer");
    (rec.key.tile(), layer)
}

/// Decode the wire format header from a SortRecord's data payload.
/// Returns (osm_id, geom_type_byte, geom_cmd_count).
fn decode_data_header(data: &[u8]) -> (u64, u8, u32) {
    let osm_id = u64::from_le_bytes(data[0..8].try_into().expect("feature ID bytes"));
    let gt = data[8];
    let cmd_count = u32::from_le_bytes(data[9..13].try_into().expect("command count bytes"));
    (osm_id, gt, cmd_count)
}

/// Decode the attribute count from a SortRecord's data payload.
fn decode_attr_count(data: &[u8]) -> u8 {
    let cmd_count = usize::try_from(decode_data_header(data).2).expect("command count fits usize");
    let attr_start = 13 + cmd_count * 4;
    data[attr_start]
}

fn decode_commands_to_abs_coords(cmds: &[u32]) -> Vec<(i32, i32)> {
    crate::mvt::decode::decode_positions(cmds)
}

fn contains_point_near(points: &[(i32, i32)], expected: (i32, i32)) -> bool {
    points
        .iter()
        .any(|&(x, y)| (x - expected.0).abs() <= 1 && (y - expected.1).abs() <= 1)
}

fn record_polygon_rings(rec: &SortRecord) -> Vec<Vec<(i32, i32)>> {
    let lb = decode_to_layer(&rec.data);
    crate::mvt::decode::polygon_rings(&lb.features()[0].geometry)
}

fn assert_no_backtrack_in_records(records: &[SortRecord]) {
    assert!(
        !records.is_empty(),
        "fixture should emit at least one feature"
    );
    for rec in records {
        for ring in record_polygon_rings(rec) {
            for i in 2..ring.len() {
                assert_ne!(ring[i], ring[i - 2], "A-B-A backtrack in {ring:?}");
            }
        }
    }
}

fn assert_simple_record_rings(records: &[SortRecord]) {
    assert!(
        !records.is_empty(),
        "fixture should emit at least one feature"
    );
    for rec in records {
        for ring in record_polygon_rings(rec) {
            assert!(
                geometry::polygon::ring_is_simple(&ring),
                "non-simple ring {ring:?}"
            );
        }
    }
}

// -----------------------------------------------------------------------
// emit_point_or_centroid tests (formerly emit_point_feature)
// -----------------------------------------------------------------------

#[test]
fn point_emits_nothing_for_empty_coords() {
    let m = test_layer_match(Layer::Pois, GeomExpect::Point);
    let bbox = MercBbox {
        min_x: 0.0,
        min_y: 0.0,
        max_x: 1.0,
        max_y: 1.0,
    };
    let mut records = Vec::new();
    let mut scratch = PointEmitScratch::new();
    let count = emit_point_or_centroid(1, &[], None, &bbox, &m, 0, 0, &mut records, &mut scratch);
    assert_eq!(count, 0);
    assert!(records.is_empty());
}

#[test]
fn point_record_preserves_id_geometry_and_tags() {
    let m = test_layer_match(Layer::Pois, GeomExpect::Point);
    let coords = [Point { x: 0.5, y: 0.5 }];
    let bbox = MercBbox {
        min_x: 0.0,
        min_y: 0.0,
        max_x: 1.0,
        max_y: 1.0,
    };
    let mut records = Vec::new();
    let mut scratch = PointEmitScratch::new();
    emit_point_or_centroid(
        42,
        &coords,
        None,
        &bbox,
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
    );
    assert_eq!(records.len(), 1);

    let rec = &records[0];

    // Sort key: tile_id for z=0/x=0/y=0, layer = Pois
    let (tile_id, layer) = decode_key(rec);
    assert_eq!(tile_id, TileId::at(0, 0, 0));
    assert_eq!(layer, Layer::Pois);

    // Wire format: osm_id=42, geom_type=Point(1), has geometry commands
    let (osm_id, gt, cmd_count) = decode_data_header(&rec.data);
    assert_eq!(osm_id, 42);
    assert_eq!(gt, 1); // Point
    assert!(cmd_count > 0, "point should have geometry commands");

    // Attributes: 1 attr ("kind" = "test")
    assert_eq!(decode_attr_count(&rec.data), 1);

    // Full decode roundtrip
    let lb = decode_to_layer(&rec.data);
    assert_eq!(lb.features().len(), 1);
    let f = &lb.features()[0];
    assert_eq!(f.id, Some(42));
    assert_eq!(f.geom_type, mvt::GeomType::Point);
    let (k0, v0) = f.tags[0];
    assert_eq!(
        lb.keys()[usize::try_from(k0).expect("key index fits usize")].as_str(),
        "kind"
    );
    assert_eq!(
        lb.values()[usize::try_from(v0).expect("value index fits usize")],
        mvt::Value::String("water".to_string())
    );
}

#[test]
fn addresses_use_centroid_only_for_convex_polygons_without_holes() {
    let convex = vec![
        Point::new(0.1, 0.1),
        Point::new(0.9, 0.1),
        Point::new(0.9, 0.9),
        Point::new(0.1, 0.9),
        Point::new(0.1, 0.1),
    ];
    let concave = vec![
        Point::new(0.1, 0.1),
        Point::new(0.9, 0.1),
        Point::new(0.9, 0.9),
        Point::new(0.7, 0.9),
        Point::new(0.7, 0.3),
        Point::new(0.3, 0.3),
        Point::new(0.3, 0.9),
        Point::new(0.1, 0.9),
        Point::new(0.1, 0.1),
    ];
    let hole = vec![
        Point::new(0.3, 0.3),
        Point::new(0.6, 0.3),
        Point::new(0.6, 0.6),
        Point::new(0.3, 0.6),
        Point::new(0.3, 0.3),
    ];
    let m = test_layer_match(Layer::Addresses, GeomExpect::PolygonCentroid);
    for (ring, holes, use_surface) in [
        (&convex, vec![], false),
        (&concave, vec![], true),
        (&convex, vec![hole], true),
    ] {
        let mut records = Vec::new();
        let mut scratch = PointEmitScratch::new();
        emit_point_or_centroid(
            42,
            ring,
            Some(&holes),
            &merc_bbox(ring),
            &m,
            0,
            0,
            &mut records,
            &mut scratch,
        );
        assert_eq!(records.len(), 1);
        let layer = decode_to_layer(&records[0].data);
        let points = decode_commands_to_abs_coords(&layer.features()[0].geometry);
        let expected = if use_surface {
            geometry::surface::point_on_surface_with_holes(ring, &holes).expect("surface point")
        } else {
            Point::new(0.5, 0.5)
        };
        assert_eq!(
            points,
            vec![geometry::projection::merc_to_tile_px(&expected, 0, 0, 0)]
        );
        let point = Point::new(
            f64::from(points[0].0) / 4096.0,
            f64::from(points[0].1) / 4096.0,
        );
        assert!(geometry::polygon::point_in_polygon(&point, ring));
        assert!(
            !holes
                .iter()
                .any(|hole| geometry::polygon::point_in_polygon(&point, hole))
        );
    }
}

#[test]
fn water_label_centroid_subtracts_holes_and_ignores_vertex_density() {
    let outer = vec![
        Point::new(0.125, 0.125),
        Point::new(0.5, 0.125), // Extra collinear vertex must not weight the label.
        Point::new(0.875, 0.125),
        Point::new(0.875, 0.875),
        Point::new(0.125, 0.875),
        Point::new(0.125, 0.125),
    ];
    let hole = vec![
        Point::new(0.5, 0.375),
        Point::new(0.75, 0.375),
        Point::new(0.75, 0.625),
        Point::new(0.5, 0.625),
        Point::new(0.5, 0.375),
    ];
    let m = test_layer_match(Layer::WaterPolygonsLabels, GeomExpect::PolygonCentroid);
    // Outer area = 9/16 at x=1/2; hole area = 1/16 at x=5/8.
    // Net centroid x = 31/64, y = 1/2, exactly representable on the z0 grid.
    for (ring, hole) in [
        (outer.clone(), hole.clone()),
        (
            outer.into_iter().rev().skip(1).collect(),
            hole.into_iter().rev().collect(),
        ),
    ] {
        let mut records = Vec::new();
        let mut scratch = PointEmitScratch::new();
        let count = emit_point_or_centroid(
            42,
            &ring,
            Some(&[hole]),
            &merc_bbox(&ring),
            &m,
            0,
            0,
            &mut records,
            &mut scratch,
        );
        assert_eq!(count, 1);
        let layer = decode_to_layer(&records[0].data);
        assert_eq!(
            decode_commands_to_abs_coords(&layer.features()[0].geometry),
            vec![(1984, 2048)],
        );
    }
}

#[test]
fn dispatch_namespaces_mixed_source_ids_on_the_wire() {
    let outer = vec![
        Point::new(0.25, 0.25),
        Point::new(0.75, 0.25),
        Point::new(0.75, 0.75),
        Point::new(0.25, 0.75),
        Point::new(0.25, 0.25),
    ];
    let point = Point::new(0.5, 0.5);
    let m = test_layer_match(Layer::Pois, GeomExpect::PolygonPointOnSurface);
    let caps = [None; Layer::count()];
    let ctx = EmitCtx {
        window: ZoomRange::new(0, 0).expect("valid zoom range"),
        fanout_caps: &caps,
        polygon_simplify_factor: 1.0,
    };
    let pins = rustc_hash::FxHashSet::default();
    let mut point_scratch = PointEmitScratch::new();
    let mut line = LineEmitScratch::new();
    let mut polygon = PolygonEmitScratch::new();
    let mut area = MultipolygonEmitScratch::new();
    let mut fanout = FanoutStats::new();
    let mut ids = Vec::new();
    for source in 0..3 {
        let geometry = match source {
            0 => FeatureGeometry::Node(&point),
            1 => FeatureGeometry::Way {
                coords: &outer,
                pins: &[],
                line_start_required: false,
                line: &mut line,
                polygon: &mut polygon,
                fanout: &mut fanout,
            },
            _ => FeatureGeometry::Area {
                outer: &outer,
                inners: &[],
                pins: &pins,
                polygon: &mut area,
                fanout: &mut fanout,
            },
        };
        let mut records = Vec::new();
        assert_eq!(
            emit_match(42, geometry, &m, &ctx, &mut records, &mut point_scratch),
            Ok(1),
        );
        let layer = decode_to_layer(&records[0].data);
        ids.push(layer.features()[0].id);
    }
    assert_eq!(ids, vec![Some(421), Some(422), Some(423)]);

    // Single-source ids keep all their original bits.
    let m = test_layer_match(Layer::PlaceLabels, GeomExpect::Point);
    let mut records = Vec::new();
    assert_eq!(
        emit_match(
            u64::MAX,
            FeatureGeometry::Node(&point),
            &m,
            &ctx,
            &mut records,
            &mut point_scratch,
        ),
        Ok(1),
    );
    assert_eq!(
        decode_to_layer(&records[0].data).features()[0].id,
        Some(u64::MAX),
    );
}

#[test]
fn emit_point_multi_zoom_tile_ids_differ() {
    let m = test_layer_match(Layer::Pois, GeomExpect::Point);
    // Use a point clearly inside one z1 tile (not on a boundary)
    let coords = [Point { x: 0.25, y: 0.25 }];
    let bbox = MercBbox {
        min_x: 0.25,
        min_y: 0.25,
        max_x: 0.25,
        max_y: 0.25,
    };
    let mut records = Vec::new();
    let mut scratch = PointEmitScratch::new();
    emit_point_or_centroid(
        7,
        &coords,
        None,
        &bbox,
        &m,
        0,
        1,
        &mut records,
        &mut scratch,
    );

    // Should get 1 record at z=0 and 1 record at z=1 = 2 total
    assert_eq!(records.len(), 2);

    // The tile IDs should differ (z0 vs z1 are different Hilbert IDs)
    let (tid0, _) = decode_key(&records[0]);
    let (tid1, _) = decode_key(&records[1]);
    assert_ne!(tid0, tid1, "z0 and z1 tile IDs should differ");

    // Both should decode to the same osm_id
    let (id0, _, _) = decode_data_header(&records[0].data);
    let (id1, _, _) = decode_data_header(&records[1].data);
    assert_eq!(id0, 7);
    assert_eq!(id1, 7);
}

// -----------------------------------------------------------------------
// emit_line_feature tests
// -----------------------------------------------------------------------

#[test]
fn line_emits_nothing_for_one_point() {
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let coords = [Point { x: 0.5, y: 0.5 }];
    let mut records = Vec::new();
    let mut scratch = LineEmitScratch::new();
    let count = emit_line_feature(
        101,
        &coords,
        &[],
        false,
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
    );
    assert_eq!(count, 0);
    assert!(records.is_empty());
}

#[test]
fn line_record_preserves_vertices_and_identity() {
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let coords = [Point { x: 0.3, y: 0.3 }, Point { x: 0.7, y: 0.7 }];
    let mut records = Vec::new();
    let mut scratch = LineEmitScratch::new();
    emit_line_feature(
        100,
        &coords,
        &[],
        false,
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
    );
    assert_eq!(records.len(), 1);

    let rec = &records[0];

    // Sort key
    let (tile_id, layer) = decode_key(rec);
    assert_eq!(tile_id, TileId::at(0, 0, 0));
    assert_eq!(layer, Layer::Streets);

    // Wire format
    let (osm_id, gt, cmd_count) = decode_data_header(&rec.data);
    assert_eq!(osm_id, 100);
    assert_eq!(gt, 2); // LineString
    assert!(cmd_count >= 2, "linestring needs MoveTo + LineTo commands");

    // Full decode roundtrip
    let lb = decode_to_layer(&rec.data);
    let f = &lb.features()[0];
    assert_eq!(f.id, Some(100));
    assert_eq!(f.geom_type, mvt::GeomType::LineString);
    assert_eq!(f.tags.len(), 1);
}

#[test]
fn emit_line_cascading_simplification() {
    // A line that should survive at z=14 but may get simplified away at low zoom.
    // At z=0, simplification tolerance is very large, so a short line may vanish.
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let coords = [
        Point {
            x: 0.500_000,
            y: 0.500_000,
        },
        Point {
            x: 0.500_001,
            y: 0.500_001,
        },
    ];
    let mut records = Vec::new();
    let mut scratch = LineEmitScratch::new();
    emit_line_feature(
        99,
        &coords,
        &[],
        false,
        &m,
        0,
        14,
        &mut records,
        &mut scratch,
    );

    // At z=14 this line is ~0.4 pixel which is sub-pixel, but Streets skips
    // the size filter, so it should still produce a record at z=14.
    // At lower zooms, simplification may collapse it.
    let z14_records: Vec<_> = records
        .iter()
        .filter(|r| {
            let tid = r.key.tile();
            let (z, _, _) = zxy(tid);
            z == 14
        })
        .collect();
    assert!(
        !z14_records.is_empty(),
        "line should survive at z=14 for Streets layer"
    );
}

#[test]
fn emit_line_simplifies_every_zoom_from_the_source() {
    // The middle vertex deviates 1.5 z13 tolerances: z13 keeps it, z12
    // (tolerance doubled) must drop it. A zoom-to-zoom cascade whose skip read
    // the z13 removed-point deviation (zero here) as convergence kept it.
    let t = geometry::simplify::simplify_tolerance(13);
    let (ox, oy) = (0.5 + 1e-5, 0.5 + 1e-5);
    let coords = [
        Point { x: ox, y: oy },
        Point {
            x: ox + 10.0 * t,
            y: oy + 1.5 * t,
        },
        Point {
            x: ox + 20.0 * t,
            y: oy,
        },
    ];
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let vertices_at = |z: u8| {
        let mut records = Vec::new();
        let mut scratch = LineEmitScratch::new();
        emit_line_feature(
            1,
            &coords,
            &[false; 3],
            false,
            &m,
            z,
            z,
            &mut records,
            &mut scratch,
        );
        assert_eq!(records.len(), 1, "z{z} should emit one record");
        let lb = decode_to_layer(&records[0].data);
        decode_commands_to_abs_coords(&lb.features()[0].geometry).len()
    };
    assert_eq!(vertices_at(13), 3);
    assert_eq!(vertices_at(12), 2);
    let mut full = Vec::new();
    let mut scratch = LineEmitScratch::new();
    emit_line_feature(
        1,
        &coords,
        &[false; 3],
        false,
        &m,
        12,
        14,
        &mut full,
        &mut scratch,
    );
    let z12: Vec<_> = full
        .iter()
        .filter(|r| zxy(decode_key(r).0).0 == 12)
        .collect();
    assert_eq!(z12.len(), 1);
    let lb = decode_to_layer(&z12[0].data);
    assert_eq!(
        decode_commands_to_abs_coords(&lb.features()[0].geometry).len(),
        2,
        "a full-range emission must simplify z12 as a direct z12 emission does"
    );
}

#[test]
fn emit_line_preserve_mask_keeps_required_vertices() {
    // Each zoom simplifies the source directly; the pin must survive where
    // the same emission without the pin drops the vertex.
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let coords = [
        Point { x: 0.1, y: 0.10000 },
        Point { x: 0.3, y: 0.10001 },
        Point { x: 0.5, y: 0.10002 }, // pin this vertex
        Point { x: 0.7, y: 0.10001 },
        Point { x: 0.9, y: 0.10000 },
    ];

    let mut records_pinned = Vec::new();
    let mut scratch_pinned = LineEmitScratch::new();
    emit_line_feature(
        1099,
        &coords,
        &[false, false, true, false, false],
        false,
        &m,
        0,
        0,
        &mut records_pinned,
        &mut scratch_pinned,
    );
    assert_eq!(records_pinned.len(), 1);

    let mut records_plain = Vec::new();
    let mut scratch_plain = LineEmitScratch::new();
    emit_line_feature(
        1099,
        &coords,
        &[false; 5],
        false,
        &m,
        0,
        0,
        &mut records_plain,
        &mut scratch_plain,
    );
    assert_eq!(records_plain.len(), 1);

    let mut target_tc = Vec::new();
    geometry::tiles::to_tile_coords_into(&mut target_tc, &[Point { x: 0.5, y: 0.10002 }], 0, 0, 0);
    let expected = target_tc[0];

    let plain_lb = decode_to_layer(&records_plain[0].data);
    let plain_pts = decode_commands_to_abs_coords(&plain_lb.features()[0].geometry);
    assert!(
        !plain_pts.contains(&expected),
        "unpinned emission at z0 should drop the vertex, got {plain_pts:?}"
    );

    let pinned_lb = decode_to_layer(&records_pinned[0].data);
    let pinned_pts = decode_commands_to_abs_coords(&pinned_lb.features()[0].geometry);
    assert!(
        pinned_pts.contains(&expected),
        "pinned line geometry should retain required shared vertex {expected:?}"
    );
}

#[test]
fn emit_closed_line_keeps_its_start_only_when_required() {
    // A thin closed way starting mid-side. Closed-line simplification does
    // not depend on the start, so z0 drops it; the raw-input flag (block-local
    // pins cannot vouch that the start is no junction) keeps it.
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let start = Point { x: 0.5, y: 0.1 };
    let coords = [
        start,
        Point { x: 0.9, y: 0.1 },
        Point { x: 0.9, y: 0.10001 },
        Point { x: 0.1, y: 0.10001 },
        Point { x: 0.1, y: 0.1 },
        start,
    ];
    let mut target_tc = Vec::new();
    geometry::tiles::to_tile_coords_into(&mut target_tc, &[start], 0, 0, 0);
    let expected = target_tc[0];
    for required in [false, true] {
        let mut records = Vec::new();
        let mut scratch = LineEmitScratch::new();
        emit_line_feature(
            1,
            &coords,
            &[false; 6],
            required,
            &m,
            0,
            0,
            &mut records,
            &mut scratch,
        );
        assert_eq!(records.len(), 1);
        let lb = decode_to_layer(&records[0].data);
        let pts = decode_commands_to_abs_coords(&lb.features()[0].geometry);
        assert_eq!(
            pts.contains(&expected),
            required,
            "required {required}: got {pts:?}"
        );
    }
}

// -----------------------------------------------------------------------
// emit_polygon_feature tests
// -----------------------------------------------------------------------

#[test]
fn polygon_emits_nothing_for_three_unclosed_vertices() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let coords = [
        Point { x: 0.3, y: 0.3 },
        Point { x: 0.7, y: 0.3 },
        Point { x: 0.5, y: 0.7 },
    ];
    let mut records = Vec::new();
    let mut scratch = PolygonEmitScratch::new();
    let count = emit_polygon_feature(
        201,
        &coords,
        &[],
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(count, 0);
    assert!(records.is_empty());
}

#[test]
fn polygon_record_preserves_id_ring_and_tags() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let coords = [
        Point { x: 0.3, y: 0.3 },
        Point { x: 0.7, y: 0.3 },
        Point { x: 0.7, y: 0.7 },
        Point { x: 0.3, y: 0.7 },
        Point { x: 0.3, y: 0.3 },
    ];
    let mut records = Vec::new();
    let mut scratch = PolygonEmitScratch::new();
    emit_polygon_feature(
        200,
        &coords,
        &[],
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(records.len(), 1);

    let rec = &records[0];

    // Sort key
    let (tile_id, layer) = decode_key(rec);
    assert_eq!(tile_id, TileId::at(0, 0, 0));
    assert_eq!(layer, Layer::Buildings);

    // Wire format
    let (osm_id, gt, cmd_count) = decode_data_header(&rec.data);
    assert_eq!(osm_id, 200);
    assert_eq!(gt, 3); // Polygon
    // A polygon ring needs MoveTo + LineTo(n-1) + ClosePath = at least 3 commands
    assert!(
        cmd_count >= 3,
        "polygon should have MoveTo + LineTo + ClosePath"
    );

    // Attributes
    assert_eq!(decode_attr_count(&rec.data), 1);

    // Full decode roundtrip
    let lb = decode_to_layer(&rec.data);
    let f = &lb.features()[0];
    assert_eq!(f.id, Some(200));
    assert_eq!(f.geom_type, mvt::GeomType::Polygon);
    let (k0, v0) = f.tags[0];
    assert_eq!(
        lb.keys()[usize::try_from(k0).expect("key index fits usize")].as_str(),
        "kind"
    );
    assert_eq!(
        lb.values()[usize::try_from(v0).expect("value index fits usize")],
        mvt::Value::String("water".to_string())
    );
}

#[test]
fn emit_polygon_zoom_dependent_attrs() {
    // Attribute with min_zoom=10 should only appear at z>=10.
    // Use a tiny polygon that fits in a single tile at each test zoom.
    let m_z0 = LayerMatch {
        layer: Layer::Buildings,
        min_zoom: 0,
        geom_expect: GeomExpect::Polygon,
        paint_rank: 0,
        attrs: smallvec![
            Attr::for_test("kind", AttrValue::Str(Cow::Borrowed("water")), 0),
            Attr::for_test("height", AttrValue::Float(15.0), 10),
        ],
    };
    let coords_z0 = [
        Point { x: 0.3, y: 0.3 },
        Point { x: 0.7, y: 0.3 },
        Point { x: 0.7, y: 0.7 },
        Point { x: 0.3, y: 0.7 },
        Point { x: 0.3, y: 0.3 },
    ];
    // At z=0: only 1 attr ("kind", min_zoom=0)
    let mut records = Vec::new();
    let mut scratch = PolygonEmitScratch::new();
    emit_polygon_feature(
        300,
        &coords_z0,
        &[],
        &m_z0,
        0,
        0,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(records.len(), 1);
    let lb = decode_to_layer(&records[0].data);
    let f = &lb.features()[0];
    assert_eq!(
        f.tags.len(),
        1,
        "at z=0 only the always-on attr should be present"
    );

    // At z=14: both attrs. Use a tiny polygon inside one z=14 tile.
    let m_z14 = LayerMatch {
        layer: Layer::Buildings,
        min_zoom: 14,
        geom_expect: GeomExpect::Polygon,
        paint_rank: 0,
        attrs: smallvec![
            Attr::for_test("kind", AttrValue::Str(Cow::Borrowed("water")), 0),
            Attr::for_test("height", AttrValue::Float(15.0), 10),
        ],
    };
    let coords_z14 = [
        Point {
            x: 0.500_00,
            y: 0.500_00,
        },
        Point {
            x: 0.500_05,
            y: 0.500_00,
        },
        Point {
            x: 0.500_05,
            y: 0.500_05,
        },
        Point {
            x: 0.500_00,
            y: 0.500_05,
        },
        Point {
            x: 0.500_00,
            y: 0.500_00,
        },
    ];
    records.clear();
    emit_polygon_feature(
        300,
        &coords_z14,
        &[],
        &m_z14,
        14,
        14,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(records.len(), 1);
    let lb = decode_to_layer(&records[0].data);
    let f = &lb.features()[0];
    assert_eq!(f.tags.len(), 2, "at z=14 both attrs should be present");
    let (k1, v1) = f.tags[1];
    assert_eq!(
        lb.keys()[usize::try_from(k1).expect("key index fits usize")].as_str(),
        "height"
    );
    assert_eq!(
        lb.values()[usize::try_from(v1).expect("value index fits usize")],
        mvt::Value::Double(15.0)
    );
}

#[test]
fn emit_polygon_normalizes_self_intersecting_ring_below_z14() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    // Bow-tie ring (self-intersecting). Its lobes cancel in the shoelace sum,
    // but under NonZero fill both are filled - which is also what MapLibre
    // draws for the raw ring - so normalization emits the lobes instead of
    // the feature vanishing.
    let coords = [
        Point { x: 0.3, y: 0.3 },
        Point { x: 0.7, y: 0.7 },
        Point { x: 0.3, y: 0.7 },
        Point { x: 0.7, y: 0.3 },
        Point { x: 0.3, y: 0.3 },
    ];

    let mut records = Vec::new();
    let mut scratch = PolygonEmitScratch::new();
    let count = emit_polygon_feature(
        500,
        &coords,
        &[],
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    // Normalization yields two disjoint lobes, each emitted as its own polygon.
    assert_eq!(count, 2, "count {count}, records {}", records.len());
    assert_eq!(records.len(), 2);
    for rec in &records {
        let (osm_id, geom_type, cmd_count) = decode_data_header(&rec.data);
        assert_eq!(osm_id, 500);
        assert_eq!(geom_type, 3);
        assert!(cmd_count > 0);
    }
}

#[test]
fn emit_polygon_preserve_mask_keeps_required_vertices() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let target = Point {
        x: 0.500_050_0,
        y: 0.500_010_2,
    };
    let coords = [
        Point {
            x: 0.500_010_0,
            y: 0.500_010_0,
        },
        Point {
            x: 0.500_030_0,
            y: 0.500_010_1,
        },
        target,
        Point {
            x: 0.500_070_0,
            y: 0.500_010_1,
        },
        Point {
            x: 0.500_090_0,
            y: 0.500_010_0,
        },
        Point {
            x: 0.500_090_0,
            y: 0.500_090_0,
        },
        Point {
            x: 0.500_010_0,
            y: 0.500_090_0,
        },
        Point {
            x: 0.500_010_0,
            y: 0.500_010_0,
        },
    ];

    let mut records_plain = Vec::new();
    let mut records_pinned = Vec::new();
    let mut scratch_plain = PolygonEmitScratch::new();
    let mut scratch_pinned = PolygonEmitScratch::new();
    emit_polygon_feature(
        900,
        &coords,
        &[false; 8],
        &m,
        13,
        13,
        &mut records_plain,
        &mut scratch_plain,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_polygon_feature(
        900,
        &coords,
        &[false, false, true, false, false, false, false, false],
        &m,
        13,
        13,
        &mut records_pinned,
        &mut scratch_pinned,
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(records_plain.len(), 1);
    assert_eq!(records_pinned.len(), 1);
    let (tile_id, _) = decode_key(&records_pinned[0]);
    let (z, tx, ty) = zxy(tile_id);
    let mut target_tc = Vec::new();
    geometry::tiles::to_tile_coords_into(&mut target_tc, &[target], tx, ty, z);
    let expected = target_tc[0];
    let plain_lb = decode_to_layer(&records_plain[0].data);
    let pinned_lb = decode_to_layer(&records_pinned[0].data);
    let plain_pts = decode_commands_to_abs_coords(&plain_lb.features()[0].geometry);
    let pinned_pts = decode_commands_to_abs_coords(&pinned_lb.features()[0].geometry);
    assert!(
        contains_point_near(&pinned_pts, expected),
        "expected {expected:?}, pinned={pinned_pts:?}, plain={plain_pts:?}",
    );
    assert!(!contains_point_near(&plain_pts, expected));
}
#[test]
fn emit_multipolygon_preserve_keys_keep_required_vertices() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let target = Point {
        x: 0.500_050_0,
        y: 0.500_010_2,
    };
    let outer = vec![
        Point {
            x: 0.500_010_0,
            y: 0.500_010_0,
        },
        Point {
            x: 0.500_030_0,
            y: 0.500_010_1,
        },
        target,
        Point {
            x: 0.500_070_0,
            y: 0.500_010_1,
        },
        Point {
            x: 0.500_090_0,
            y: 0.500_010_0,
        },
        Point {
            x: 0.500_090_0,
            y: 0.500_090_0,
        },
        Point {
            x: 0.500_010_0,
            y: 0.500_090_0,
        },
        Point {
            x: 0.500_010_0,
            y: 0.500_010_0,
        },
    ];
    let inners: Vec<Vec<Point>> = Vec::new();
    let mut keys = rustc_hash::FxHashSet::default();
    keys.insert(merc_point_key(&target));

    let mut records_plain = Vec::new();
    let mut records_pinned = Vec::new();
    let mut emit_plain = MultipolygonEmitScratch::new();
    let mut emit_pinned = MultipolygonEmitScratch::new();

    emit_multipolygon_feature(
        990,
        &outer,
        &inners,
        None,
        &m,
        13,
        13,
        &mut records_plain,
        &mut emit_plain,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        990,
        &outer,
        &inners,
        Some(&keys),
        &m,
        13,
        13,
        &mut records_pinned,
        &mut emit_pinned,
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(records_plain.len(), 1);
    assert_eq!(records_pinned.len(), 1);
    let (tile_id, _) = decode_key(&records_pinned[0]);
    let (z, tx, ty) = zxy(tile_id);
    let mut target_tc = Vec::new();
    geometry::tiles::to_tile_coords_into(&mut target_tc, &[target], tx, ty, z);
    let expected = target_tc[0];
    let plain_lb = decode_to_layer(&records_plain[0].data);
    let pinned_lb = decode_to_layer(&records_pinned[0].data);
    let plain_pts = decode_commands_to_abs_coords(&plain_lb.features()[0].geometry);
    let pinned_pts = decode_commands_to_abs_coords(&pinned_lb.features()[0].geometry);
    assert!(contains_point_near(&pinned_pts, expected));
    assert!(!contains_point_near(&plain_pts, expected));
}
#[test]
fn emit_multipolygon_relation_derived_shared_keys_preserve_vertices() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let target = Point {
        x: 0.500_050_0,
        y: 0.500_010_2,
    };
    let outer = vec![
        Point {
            x: 0.500_010_0,
            y: 0.500_010_0,
        },
        Point {
            x: 0.500_030_0,
            y: 0.500_010_1,
        },
        target,
        Point {
            x: 0.500_070_0,
            y: 0.500_010_1,
        },
        Point {
            x: 0.500_090_0,
            y: 0.500_010_0,
        },
        Point {
            x: 0.500_090_0,
            y: 0.500_090_0,
        },
        Point {
            x: 0.500_010_0,
            y: 0.500_090_0,
        },
        Point {
            x: 0.500_010_0,
            y: 0.500_010_0,
        },
    ];
    let relation_members = vec![
        MemberWay {
            role: WayRole::Outer,
            coords: vec![Point { x: 0.0, y: 0.0 }, target, Point { x: 0.0, y: 0.2 }],
        },
        MemberWay {
            role: WayRole::Outer,
            coords: vec![Point { x: 1.0, y: 0.0 }, target, Point { x: 1.0, y: 0.2 }],
        },
    ];
    let shared_keys = relation_shared_vertex_keys(&relation_members);
    assert!(shared_keys.contains(&merc_point_key(&target)));

    let mut records_plain = Vec::new();
    let mut records_pinned = Vec::new();
    let mut emit_plain = MultipolygonEmitScratch::new();
    let mut emit_pinned = MultipolygonEmitScratch::new();

    emit_multipolygon_feature(
        991,
        &outer,
        &[],
        None,
        &m,
        13,
        13,
        &mut records_plain,
        &mut emit_plain,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        991,
        &outer,
        &[],
        Some(&shared_keys),
        &m,
        13,
        13,
        &mut records_pinned,
        &mut emit_pinned,
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(records_plain.len(), 1);
    assert_eq!(records_pinned.len(), 1);
    let (tile_id, _) = decode_key(&records_pinned[0]);
    let (z, tx, ty) = zxy(tile_id);
    let mut target_tc = Vec::new();
    geometry::tiles::to_tile_coords_into(&mut target_tc, &[target], tx, ty, z);
    let expected = target_tc[0];
    let plain_lb = decode_to_layer(&records_plain[0].data);
    let pinned_lb = decode_to_layer(&records_pinned[0].data);
    let plain_pts = decode_commands_to_abs_coords(&plain_lb.features()[0].geometry);
    let pinned_pts = decode_commands_to_abs_coords(&pinned_lb.features()[0].geometry);
    assert!(contains_point_near(&pinned_pts, expected));
    assert!(!contains_point_near(&plain_pts, expected));
}

#[test]
fn multipolygon_with_two_outers_and_nested_holes_emits_two_clean_features() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let outer_a = vec![
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.30, y: 0.10 },
        Point { x: 0.30, y: 0.30 },
        Point { x: 0.10, y: 0.30 },
        Point { x: 0.10, y: 0.10 },
    ];
    let hole_a = vec![vec![
        Point { x: 0.16, y: 0.16 },
        Point { x: 0.24, y: 0.16 },
        Point { x: 0.24, y: 0.24 },
        Point { x: 0.16, y: 0.24 },
        Point { x: 0.16, y: 0.16 },
    ]];
    let outer_b = vec![
        Point { x: 0.60, y: 0.60 },
        Point { x: 0.80, y: 0.60 },
        Point { x: 0.80, y: 0.80 },
        Point { x: 0.60, y: 0.80 },
        Point { x: 0.60, y: 0.60 },
    ];
    let hole_b = vec![vec![
        Point { x: 0.66, y: 0.66 },
        Point { x: 0.74, y: 0.66 },
        Point { x: 0.74, y: 0.74 },
        Point { x: 0.66, y: 0.74 },
        Point { x: 0.66, y: 0.66 },
    ]];

    let mut records = Vec::new();
    let mut emit_scratch = MultipolygonEmitScratch::new();
    emit_multipolygon_feature(
        9902,
        &outer_a,
        &hole_a,
        None,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        9903,
        &outer_b,
        &hole_b,
        None,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(records.len(), 2);
    assert_simple_record_rings(&records);
}

#[test]
fn collapsed_multipolygon_regressions_emit_nothing() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let zero_area_outer = vec![
        Point { x: 0.20, y: 0.20 },
        Point { x: 0.30, y: 0.20 },
        Point { x: 0.40, y: 0.20 },
        Point { x: 0.20, y: 0.20 },
    ];
    let large_hole = vec![vec![
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.50, y: 0.10 },
        Point { x: 0.50, y: 0.50 },
        Point { x: 0.10, y: 0.50 },
        Point { x: 0.10, y: 0.10 },
    ]];
    let tiny_outer = vec![
        Point {
            x: 0.500_000,
            y: 0.500_000,
        },
        Point {
            x: 0.500_001,
            y: 0.500_000,
        },
        Point {
            x: 0.500_001,
            y: 0.500_001,
        },
        Point {
            x: 0.500_000,
            y: 0.500_001,
        },
        Point {
            x: 0.500_000,
            y: 0.500_000,
        },
    ];
    let bigger_than_outer_hole = vec![vec![
        Point {
            x: 0.499_990,
            y: 0.499_990,
        },
        Point {
            x: 0.500_010,
            y: 0.499_990,
        },
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
        Point {
            x: 0.499_990,
            y: 0.500_010,
        },
        Point {
            x: 0.499_990,
            y: 0.499_990,
        },
    ]];

    let mut records = Vec::new();
    let mut emit_scratch = MultipolygonEmitScratch::new();
    emit_multipolygon_feature(
        9904,
        &zero_area_outer,
        &large_hole,
        None,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        9905,
        &tiny_outer,
        &bigger_than_outer_hole,
        None,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert!(records.is_empty());
}

#[test]
fn multipolygon_emits_no_immediate_backtracks_at_any_tier() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let mut scratch = PolygonEmitScratch::new();

    let tier1 = [
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
        Point {
            x: 0.500_030,
            y: 0.500_012,
        },
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
        Point {
            x: 0.500_090,
            y: 0.500_010,
        },
        Point {
            x: 0.500_090,
            y: 0.500_090,
        },
        Point {
            x: 0.500_010,
            y: 0.500_090,
        },
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
    ];
    let mut records = Vec::new();
    emit_polygon_feature(
        9910,
        &tier1,
        &[],
        &m,
        13,
        13,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_no_backtrack_in_records(&records);

    let tier2 = [
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.12, y: 0.11 },
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.30, y: 0.10 },
        Point { x: 0.30, y: 0.30 },
        Point { x: 0.10, y: 0.30 },
        Point { x: 0.10, y: 0.10 },
    ];
    records.clear();
    emit_polygon_feature(
        9911,
        &tier2,
        &[],
        &m,
        4,
        4,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_no_backtrack_in_records(&records);

    let tier3 = [
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.12, y: 0.11 },
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.90, y: 0.10 },
        Point { x: 0.90, y: 0.90 },
        Point { x: 0.10, y: 0.90 },
        Point { x: 0.10, y: 0.10 },
    ];
    records.clear();
    emit_polygon_feature(
        9912,
        &tier3,
        &[],
        &m,
        4,
        4,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_no_backtrack_in_records(&records);
}

#[test]
fn multipolygon_emits_nothing_for_empty_outer() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let mut records = Vec::new();
    let mut emit_scratch = MultipolygonEmitScratch::new();

    let count = emit_multipolygon_feature(
        401,
        &[],
        &[],
        None,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(count, 0);
    assert!(records.is_empty());
}

#[test]
fn multipolygon_record_preserves_outer_and_hole_rings() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let outer = vec![
        Point { x: 0.20, y: 0.20 },
        Point { x: 0.80, y: 0.20 },
        Point { x: 0.80, y: 0.80 },
        Point { x: 0.20, y: 0.80 },
        Point { x: 0.20, y: 0.20 },
    ];
    let inners = vec![vec![
        Point { x: 0.40, y: 0.40 },
        Point { x: 0.60, y: 0.40 },
        Point { x: 0.60, y: 0.60 },
        Point { x: 0.40, y: 0.60 },
        Point { x: 0.40, y: 0.40 },
    ]];

    let mut records = Vec::new();
    let mut emit_scratch = MultipolygonEmitScratch::new();
    let count = emit_multipolygon_feature(
        402,
        &outer,
        &inners,
        None,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(count, 1);
    assert_eq!(records.len(), 1);

    let rec = &records[0];
    let (tile_id, layer) = decode_key(rec);
    assert_eq!(tile_id, TileId::at(0, 0, 0));
    assert_eq!(layer, Layer::Buildings);

    let (osm_id, gt, cmd_count) = decode_data_header(&rec.data);
    assert_eq!(osm_id, 402);
    assert_eq!(gt, 3);
    assert!(
        cmd_count >= 6,
        "multipolygon with hole should encode multiple ring commands"
    );

    let lb = decode_to_layer(&rec.data);
    assert_eq!(lb.features().len(), 1);
    let f = &lb.features()[0];
    assert_eq!(f.id, Some(402));
    assert_eq!(f.geom_type, mvt::GeomType::Polygon);
    assert_eq!(f.tags.len(), 1);
}

#[test]
fn emit_multipolygon_large_shape_clips_to_multiple_tiles() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let outer = vec![
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.90, y: 0.10 },
        Point { x: 0.90, y: 0.90 },
        Point { x: 0.10, y: 0.90 },
        Point { x: 0.10, y: 0.10 },
    ];
    let inners = vec![vec![
        Point { x: 0.45, y: 0.45 },
        Point { x: 0.55, y: 0.45 },
        Point { x: 0.55, y: 0.55 },
        Point { x: 0.45, y: 0.55 },
        Point { x: 0.45, y: 0.45 },
    ]];

    let mut records = Vec::new();
    let mut emit_scratch = MultipolygonEmitScratch::new();
    let count = emit_multipolygon_feature(
        403,
        &outer,
        &inners,
        None,
        &m,
        2,
        2,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(
        usize::try_from(count).expect("record count fits usize"),
        records.len()
    );
    assert!(
        records.len() > 1,
        "large multipolygon should clip into multiple z2 tiles"
    );

    for rec in &records {
        let (osm_id, gt, cmd_count) = decode_data_header(&rec.data);
        assert_eq!(osm_id, 403);
        assert_eq!(gt, 3);
        assert!(cmd_count > 0);
    }
}

#[test]
fn emit_multipolygon_drops_degenerate_inner_rings() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let outer = vec![
        Point { x: 0.20, y: 0.20 },
        Point { x: 0.80, y: 0.20 },
        Point { x: 0.80, y: 0.80 },
        Point { x: 0.20, y: 0.80 },
        Point { x: 0.20, y: 0.20 },
    ];
    let inners = vec![
        vec![Point { x: 0.30, y: 0.30 }, Point { x: 0.50, y: 0.30 }], // too short
        // A collinear ring encloses nothing under any fill rule.
        vec![
            Point { x: 0.35, y: 0.35 },
            Point { x: 0.45, y: 0.45 },
            Point { x: 0.55, y: 0.55 },
            Point { x: 0.35, y: 0.35 },
        ],
    ];
    // A self-intersecting inner is no longer dropped: NonZero normalization
    // cuts the lobe that winds against the outer and keeps the other filled,
    // which is what a NonZero renderer draws for the raw rings.

    let mut outer_only = Vec::new();
    let mut with_bad_holes = Vec::new();
    let mut emit_a = MultipolygonEmitScratch::new();
    let mut emit_b = MultipolygonEmitScratch::new();
    emit_multipolygon_feature(
        404,
        &outer,
        &[],
        None,
        &m,
        0,
        0,
        &mut outer_only,
        &mut emit_a,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        404,
        &outer,
        &inners,
        None,
        &m,
        0,
        0,
        &mut with_bad_holes,
        &mut emit_b,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(outer_only.len(), 1);
    assert_eq!(with_bad_holes.len(), 1);
    let (_, _, outer_cmd_count) = decode_data_header(&outer_only[0].data);
    let (_, _, bad_holes_cmd_count) = decode_data_header(&with_bad_holes[0].data);
    assert_eq!(
        bad_holes_cmd_count, outer_cmd_count,
        "degenerate inners should be dropped and not change emitted geometry"
    );
}

#[test]
fn emit_multipolygon_invalid_inner_rejected_below_z14_but_allowed_at_z14() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let outer = vec![
        // Keep this polygon within one z14 tile so the test checks
        // invalid-inner handling, not multi-tile fanout.
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
        Point {
            x: 0.500_040,
            y: 0.500_010,
        },
        Point {
            x: 0.500_040,
            y: 0.500_040,
        },
        Point {
            x: 0.500_010,
            y: 0.500_040,
        },
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
    ];
    let bowtie_inner = vec![vec![
        Point {
            x: 0.500_018,
            y: 0.500_018,
        },
        Point {
            x: 0.500_032,
            y: 0.500_032,
        },
        Point {
            x: 0.500_018,
            y: 0.500_032,
        },
        Point {
            x: 0.500_032,
            y: 0.500_018,
        },
        Point {
            x: 0.500_018,
            y: 0.500_018,
        },
    ]];

    let mut z13_records = Vec::new();
    let mut z14_records = Vec::new();
    let mut emit_13 = MultipolygonEmitScratch::new();
    let mut emit_14 = MultipolygonEmitScratch::new();
    emit_multipolygon_feature(
        405,
        &outer,
        &bowtie_inner,
        None,
        &m,
        13,
        13,
        &mut z13_records,
        &mut emit_13,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        405,
        &outer,
        &bowtie_inner,
        None,
        &m,
        14,
        14,
        &mut z14_records,
        &mut emit_14,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(z13_records.len(), 1);
    assert_eq!(z14_records.len(), 1);
    let (_, _, z13_cmd_count) = decode_data_header(&z13_records[0].data);
    let (_, _, z14_cmd_count) = decode_data_header(&z14_records[0].data);
    // After removing the is_valid_simple_tile_ring gate (which caused Nissum Bredning
    // feature loss), self-intersecting inners are no longer rejected at z<14.
    // Both zooms should now produce the same geometry.
    assert_eq!(
        z14_cmd_count, z13_cmd_count,
        "both zooms should produce same geometry (self-intersecting inner not rejected)"
    );
}

#[test]
fn emit_multipolygon_invalid_outer_repaired_or_dropped_by_integer_normalize() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let bowtie_outer = vec![
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
        Point {
            x: 0.500_040,
            y: 0.500_040,
        },
        Point {
            x: 0.500_010,
            y: 0.500_040,
        },
        Point {
            x: 0.500_040,
            y: 0.500_010,
        },
        Point {
            x: 0.500_010,
            y: 0.500_010,
        },
    ];

    let mut z13_records = Vec::new();
    let mut z14_records = Vec::new();
    let mut emit_13 = MultipolygonEmitScratch::new();
    let mut emit_14 = MultipolygonEmitScratch::new();

    emit_multipolygon_feature(
        4051,
        &bowtie_outer,
        &[],
        None,
        &m,
        13,
        13,
        &mut z13_records,
        &mut emit_13,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        4051,
        &bowtie_outer,
        &[],
        None,
        &m,
        14,
        14,
        &mut z14_records,
        &mut emit_14,
        None,
        1.0,
    )
    .expect("emit geometry");

    for rec in z13_records.iter().chain(&z14_records) {
        let lb = decode_to_layer(&rec.data);
        let rings = crate::mvt::decode::polygon_rings(&lb.features()[0].geometry);
        for ring in rings {
            assert!(geometry::polygon::ring_is_simple(&ring));
        }
    }
}
#[test]
fn emit_multipolygon_emits_across_zoom_range_not_just_single_zoom() {
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    let outer = vec![
        Point { x: 0.10, y: 0.10 },
        Point { x: 0.90, y: 0.10 },
        Point { x: 0.90, y: 0.90 },
        Point { x: 0.10, y: 0.90 },
        Point { x: 0.10, y: 0.10 },
    ];
    let mut records = Vec::new();
    let mut emit_scratch = MultipolygonEmitScratch::new();
    let count = emit_multipolygon_feature(
        406,
        &outer,
        &[],
        None,
        &m,
        0,
        2,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    assert_eq!(
        usize::try_from(count).expect("record count fits usize"),
        records.len()
    );
    assert!(!records.is_empty());

    let mut zooms = std::collections::BTreeSet::new();
    for rec in &records {
        let (tile_id, _) = decode_key(rec);
        let (z, _, _) = zxy(tile_id);
        zooms.insert(z);
    }
    assert!(zooms.contains(&0));
    assert!(zooms.contains(&1));
    assert!(zooms.contains(&2));
}

/// A zigzag ring or path around (0.5, 0.5), wide enough to cross several z14
/// tiles and jagged enough that simplification changes it at every zoom.
fn zigzag(closed: bool) -> Vec<Point> {
    let mut points = Vec::new();
    for i in 0..40_u32 {
        let t = f64::from(i) / 40.0;
        let wiggle = if i % 2 == 0 { 0.000_02 } else { -0.000_02 };
        points.push(Point {
            x: 0.5 + 0.000_6 * t,
            y: 0.5 + wiggle + 0.000_1 * (t * 7.0).sin(),
        });
    }
    if closed {
        for i in (0..40_u32).rev() {
            let t = f64::from(i) / 40.0;
            let wiggle = if i % 3 == 0 { 0.000_03 } else { 0.0 };
            points.push(Point {
                x: 0.5 + 0.000_6 * t,
                y: 0.500_5 + wiggle,
            });
        }
        points.push(points[0]);
    }
    points
}

/// Records sorted by key then payload, restricted to a zoom window.
fn window_records(records: &[SortRecord], lo: u8, hi: u8) -> Vec<(sort::SortKey, Vec<u8>)> {
    let mut out: Vec<(sort::SortKey, Vec<u8>)> = records
        .iter()
        .filter(|r| (lo..=hi).contains(&r.key.tile().zoom()))
        .map(|r| (r.key, r.data.to_vec()))
        .collect();
    out.sort();
    out
}

const PARITY_WINDOWS: [(u8, u8); 5] = [(0, 8), (5, 14), (9, 11), (12, 12), (14, 14)];

/// The run's zoom window truncates; it does not re-plan. Emitting under a
/// window must give exactly the full build's records at those zooms, for the
/// emitters whose construction is stateful across zooms: the unpinned line
/// cascade and the polygon pyramid.
#[test]
fn zoom_window_emission_equals_full_emission_restricted() {
    let line = zigzag(false);
    let ring = zigzag(true);
    let line_match = test_layer_match(Layer::WaterLines, GeomExpect::Line);
    let polygon_match = test_layer_match(Layer::WaterPolygons, GeomExpect::Polygon);

    let emit_line = |lo, hi| {
        let mut records = Vec::new();
        let mut scratch = LineEmitScratch::new();
        emit_line_feature(
            1,
            &line,
            &[],
            false,
            &line_match,
            lo,
            hi,
            &mut records,
            &mut scratch,
        );
        records
    };
    let emit_polygon = |lo, hi| {
        let mut records = Vec::new();
        let mut scratch = PolygonEmitScratch::new();
        emit_polygon_feature(
            2,
            &ring,
            &[],
            &polygon_match,
            lo,
            hi,
            &mut records,
            &mut scratch,
            None,
            1.0,
        )
        .expect("emit geometry");
        records
    };
    let emit_multipolygon = |lo, hi| {
        let mut records = Vec::new();
        let mut scratch = MultipolygonEmitScratch::new();
        emit_multipolygon_feature(
            3,
            &ring,
            &[],
            None,
            &polygon_match,
            lo,
            hi,
            &mut records,
            &mut scratch,
            None,
            1.0,
        )
        .expect("emit geometry");
        records
    };

    let full_line = emit_line(0, 14);
    let full_polygon = emit_polygon(0, 14);
    let full_multipolygon = emit_multipolygon(0, 14);
    assert!(!full_line.is_empty() && !full_polygon.is_empty() && !full_multipolygon.is_empty());
    for (lo, hi) in PARITY_WINDOWS {
        assert_eq!(
            window_records(&emit_line(lo, hi), 0, 14),
            window_records(&full_line, lo, hi),
            "line window z{lo}-z{hi}"
        );
        assert_eq!(
            window_records(&emit_polygon(lo, hi), 0, 14),
            window_records(&full_polygon, lo, hi),
            "polygon window z{lo}-z{hi}"
        );
        assert_eq!(
            window_records(&emit_multipolygon(lo, hi), 0, 14),
            window_records(&full_multipolygon, lo, hi),
            "multipolygon window z{lo}-z{hi}"
        );
    }
}

#[test]
fn mixed_source_ids_stay_distinct_as_javascript_numbers() {
    let mut numbers = Vec::new();
    for osm_id in [
        0,
        42,
        13_000_000_000,
        13_000_000_001,
        FeatureId::MAX_OSM_ID - 1,
        FeatureId::MAX_OSM_ID,
    ] {
        for source in [
            FeatureSource::Node,
            FeatureSource::Way,
            FeatureSource::Relation,
        ] {
            let id = FeatureId::for_osm_feature(Layer::Pois, source, osm_id).0;
            // Parsing as f64 models the consumer's JavaScript Number.
            let decimal = id.to_string();
            let number = decimal.parse::<f64>().expect("numeric feature id");
            assert_eq!(format!("{number:.0}"), decimal);
            assert!(!numbers.contains(&number), "consumer feature id collision");
            numbers.push(number);
        }
    }
}

#[test]
fn mixed_source_ids_reject_raw_ids_above_the_safe_bound() {
    assert_eq!(FeatureId::MAX_OSM_ID, 900_719_925_474_098);
    for osm_id in [FeatureId::MAX_OSM_ID + 1, u64::MAX] {
        for source in [
            FeatureSource::Node,
            FeatureSource::Way,
            FeatureSource::Relation,
        ] {
            assert!(
                std::panic::catch_unwind(|| {
                    FeatureId::for_osm_feature(Layer::Pois, source, osm_id)
                })
                .is_err()
            );
        }
    }
}

#[test]
fn dispatch_clamps_node_zooms_and_preserves_world_edge() {
    let m = LayerMatch {
        layer: Layer::PlaceLabels,
        min_zoom: 10,
        geom_expect: GeomExpect::Point,
        paint_rank: 0,
        attrs: smallvec![],
    };
    let ctx = EmitCtx {
        window: ZoomRange::new(12, 12).expect("z12 window"),
        fanout_caps: &[],
        polygon_simplify_factor: 1.0,
    };
    let p = pt(1.0, 0.500_1);
    let mut records = Vec::new();
    let mut point = PointEmitScratch::new();
    assert_eq!(
        emit_match(
            7,
            FeatureGeometry::Node(&p),
            &m,
            &ctx,
            &mut records,
            &mut point
        ),
        Ok(1)
    );
    let (z, x, _) = records[0].key.tile().coord();
    assert_eq!((z, x), (12, 4095));
}

fn assert_z1_street_line(coords: &[Point], expected: &[(u32, [(i32, i32); 2])]) {
    let m = LayerMatch {
        layer: Layer::Streets,
        min_zoom: 1,
        geom_expect: GeomExpect::Line,
        paint_rank: 0,
        attrs: smallvec![],
    };
    let mut records = Vec::new();
    let mut scratch = LineEmitScratch::new();
    let count = emit_line_feature(7, coords, &[], false, &m, 1, 1, &mut records, &mut scratch);
    assert_eq!(
        usize::try_from(count).expect("record count fits usize"),
        records.len()
    );
    assert_eq!(records.len(), expected.len());
    for (record, &(x, tile_coords)) in records.iter().zip(expected) {
        assert_eq!(record.key.tile(), TileId::at(1, x, 0));
        let mut layer = mvt::LayerBuilder::new("streets");
        crate::wire_format::add_feature_to_layer(&mut layer, &record.data)
            .expect("emitted record decodes");
        let feature = &layer.features()[0];
        assert_eq!(feature.id, Some(7));
        assert_eq!(feature.geom_type, GeomType::LineString);
        let mut commands = Vec::new();
        mvt::encode_linestring(&mut commands, &tile_coords);
        assert_eq!(feature.geometry, commands);
    }
}

#[test]
fn line_in_one_tile_is_clipped_into_its_neighbours_buffer() {
    let coords = [pt(0.507_812_5, 0.25), pt(0.523_437_5, 0.375)];
    assert_z1_street_line(
        &coords,
        &[
            (0, [(4160, 2048), (4224, 2560)]),
            (1, [(64, 2048), (192, 3072)]),
        ],
    );

    // A line on the inclusive buffer edge also belongs in both tiles.
    let coords = [pt(0.515_625, 0.25), pt(0.515_625, 0.375)];
    assert_z1_street_line(
        &coords,
        &[
            (0, [(4224, 2048), (4224, 3072)]),
            (1, [(128, 2048), (128, 3072)]),
        ],
    );
}

#[test]
fn line_away_from_tile_edges_keeps_its_tile_and_geometry() {
    let coords = [pt(0.625, 0.25), pt(0.75, 0.375)];
    assert_z1_street_line(&coords, &[(1, [(1024, 2048), (2048, 3072)])]);
}

#[test]
fn area_plain_point_and_line_are_explicit_skips() {
    // Entire square fits inside tile (2048, 2048) at z12.
    let outer = square(0.500_10, 0.500_11);
    let keys = FxHashSet::default();
    let mut polygon = MultipolygonEmitScratch::new();
    let mut point = PointEmitScratch::new();
    let mut fanout = FanoutStats::new();
    let mut records = Vec::new();
    let ctx = EmitCtx {
        window: ZoomRange::new(12, 12).expect("z12 window"),
        fanout_caps: &[],
        polygon_simplify_factor: 1.0,
    };
    for geom_expect in [GeomExpect::Point, GeomExpect::Line] {
        let m = LayerMatch {
            layer: Layer::Boundaries,
            min_zoom: 12,
            geom_expect,
            paint_rank: 0,
            attrs: smallvec![],
        };
        assert_eq!(
            emit_match(
                7,
                FeatureGeometry::Area {
                    outer: &outer,
                    inners: &[],
                    pins: &keys,
                    polygon: &mut polygon,
                    fanout: &mut fanout,
                },
                &m,
                &ctx,
                &mut records,
                &mut point
            ),
            Ok(0)
        );
    }
    assert!(records.is_empty());
}

#[test]
fn relation_pins_survive_world_translation() {
    let mut keys = FxHashSet::default();
    keys.insert(merc_point_key(&Point::new(0.25, 0.5)));
    keys.insert(merc_point_key(&Point::new(1.0, 0.5)));
    for x in [-0.75, 0.25, 1.25] {
        assert!(relation_vertex_is_pinned(&keys, &Point::new(x, 0.5)));
    }
    assert!(relation_vertex_is_pinned(&keys, &Point::new(0.0, 0.5)));
    assert!(!relation_vertex_is_pinned(&keys, &Point::new(0.5, 0.5)));
}

#[test]
fn fanout_count_includes_buffer_neighbours() {
    // The bbox fits entirely inside one tile, but all four buffered
    // cells at this corner can receive its polygon.
    let rect = IntRect {
        min_x: 4100,
        min_y: 4100,
        max_x: 4200,
        max_y: 4200,
    };
    assert_eq!(tile_count_for_base_rect(rect, 2, 2), 4);
    let rect_base = IntRect {
        min_x: rect.min_x << 12,
        min_y: rect.min_y << 12,
        max_x: rect.max_x << 12,
        max_y: rect.max_y << 12,
    };
    assert_eq!(tile_count_for_base_rect(rect_base, 14, 2), 4);
}

fn pt(x: f64, y: f64) -> Point {
    Point { x, y }
}

fn square(min: f64, max: f64) -> Vec<Point> {
    vec![
        pt(min, min),
        pt(max, min),
        pt(max, max),
        pt(min, max),
        pt(min, min),
    ]
}

fn brute_force_zoom_set(merc: &[Point], z_lo: u8, z_hi: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for z in (z_lo..=z_hi).rev() {
        if z < OSM_POLYGON_MAX_Z && geometry::simplify::merc_bbox_is_subpixel(merc, z) {
            break;
        }
        out.push(z);
    }
    out.sort_unstable();
    out
}

fn planned_zoom_set(merc: &[Point], z_lo: u8, z_hi: u8) -> Vec<u8> {
    polygon_z_start(merc, z_lo, z_hi).map_or_else(Vec::new, |start| (start..=z_hi).collect())
}

#[test]
fn zoom_set_parity_bruteforce() {
    let wide = square(0.25, 0.75);
    assert_eq!(
        planned_zoom_set(&wide, 0, 14),
        brute_force_zoom_set(&wide, 0, 14)
    );

    let tiny_z14_only = square(0.5, 0.500_000_001);
    assert_eq!(
        planned_zoom_set(&tiny_z14_only, 0, 14),
        brute_force_zoom_set(&tiny_z14_only, 0, 14)
    );
    assert_eq!(planned_zoom_set(&tiny_z14_only, 0, 14), vec![14]);

    let tiny_empty = square(0.5, 0.500_000_001);
    assert_eq!(
        planned_zoom_set(&tiny_empty, 0, 13),
        brute_force_zoom_set(&tiny_empty, 0, 13)
    );
    assert!(planned_zoom_set(&tiny_empty, 0, 13).is_empty());
}

#[test]
fn cap_suffix_property() {
    let mut pool = ContourPool::default();
    let shape = quantize_polygon_into(&square(0.1, 0.9), &[], OSM_POLYGON_MAX_Z, &mut pool)
        .expect("an in-world square is representable")
        .expect("a square survives quantization");
    let mut cap_events = Vec::new();
    let z_bottom = polygon_z_bottom_after_caps(
        &shape,
        0,
        4,
        Layer::Buildings,
        777,
        NonZeroU32::new(4),
        &mut cap_events,
    )
    .expect("low zooms stay below cap");
    assert_eq!(z_bottom, 1);
    let capped_zooms: Vec<u8> = cap_events.iter().map(|event| event.at.zoom()).collect();
    assert_eq!(capped_zooms, vec![2, 3, 4]);
    assert!(
        cap_events
            .windows(2)
            .all(|w| w[0].bbox_tiles <= w[1].bbox_tiles)
    );
}

#[test]
fn zoom_gated_attr_parity() {
    let m = LayerMatch {
        layer: Layer::Buildings,
        min_zoom: 12,
        geom_expect: GeomExpect::Polygon,
        paint_rank: 0,
        attrs: smallvec![
            Attr::for_test("kind", AttrValue::Str(Cow::Borrowed("water")), 0),
            Attr::for_test("height", AttrValue::Float(12.0), 13),
        ],
    };
    let mut records = Vec::new();
    let mut scratch = PolygonEmitScratch::new();
    let count = emit_polygon_feature(
        42,
        &square(0.500_10, 0.500_11),
        &[],
        &m,
        12,
        14,
        &mut records,
        &mut scratch,
        None,
        1.0,
    )
    .expect("emission succeeds");
    assert_eq!(
        usize::try_from(count).expect("record count fits usize"),
        records.len()
    );
    assert!(!records.is_empty());

    for rec in &records {
        let tile_id = rec.key.tile();
        let z = tile_id.zoom();
        let want_count = if z >= 13 { 2 } else { 1 };
        assert_eq!(decode_attr_count(&rec.data), want_count, "z{z}");

        let mut lb = mvt::LayerBuilder::new("test");
        crate::wire_format::add_feature_to_layer(&mut lb, &rec.data)
            .expect("emitted record decodes");
        let feature = &lb.features()[0];
        let keys: Vec<&str> = feature
            .tags
            .iter()
            .map(|(key, _)| {
                lb.keys()[usize::try_from(*key).expect("key index fits usize")].as_str()
            })
            .collect();
        if z >= 13 {
            assert!(keys.contains(&"height"));
        } else {
            assert!(!keys.contains(&"height"));
        }
    }
}
