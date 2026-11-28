use super::*;
use crate::mvt::{encode_linestring, encode_point, encode_polygon};
use crate::tile_model::{Feature, Value, commands::decode_positions};

#[test]
fn append_rebases_only_the_first_point_of_a_multi_point_move_to() {
    let mut dest = vec![command(1, 1), zigzag(8), zigzag(9)];
    let (mut cx, mut cy) = (8, 9);
    let src = [command(1, 2), zigzag(3), zigzag(5), zigzag(7), zigzag(-2)];

    append_geometry(&mut dest, &src, &mut cx, &mut cy);

    assert_eq!(
        &dest[3..],
        &[command(1, 2), zigzag(-5), zigzag(-4), zigzag(7), zigzag(-2)]
    );
    assert_eq!(decode_positions(&dest), vec![(8, 9), (3, 5), (10, 3)]);
    assert_eq!((cx, cy), (10, 3));
}

#[test]
fn append_from_origin_preserves_linestring_commands() {
    // Encode a linestring: (10,20) -> (30,40)
    let mut src = Vec::new();
    encode_linestring(&mut src, &[(10, 20), (30, 40)]);
    let mut dest = Vec::new();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    append_geometry(&mut dest, &src, &mut cx, &mut cy);
    // First geometry appended with cursor at (0,0) should be identical to source
    assert_eq!(dest, src);
    assert_eq!(cx, 30);
    assert_eq!(cy, 40);
}

#[test]
fn append_rebases_the_second_linestring() {
    // First linestring: (10,20) -> (30,40)
    let mut src1 = Vec::new();
    encode_linestring(&mut src1, &[(10, 20), (30, 40)]);
    // Second linestring: (5,5) -> (15,15)
    let mut src2 = Vec::new();
    encode_linestring(&mut src2, &[(5, 5), (15, 15)]);

    let mut dest = Vec::new();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    append_geometry(&mut dest, &src1, &mut cx, &mut cy);
    assert_eq!(cx, 30);
    assert_eq!(cy, 40);
    append_geometry(&mut dest, &src2, &mut cx, &mut cy);
    assert_eq!(cx, 15);
    assert_eq!(cy, 15);

    // Decode the concatenated geometry back to absolute coordinates
    let coords = decode_positions(&dest);
    // Should have: MoveTo(10,20), LineTo(30,40), MoveTo(5,5), LineTo(15,15)
    assert_eq!(coords, vec![(10, 20), (30, 40), (5, 5), (15, 15)]);
}

#[test]
fn append_close_path_keeps_the_last_line_to_cursor() {
    // Triangle polygon: (0,0) -> (100,0) -> (50,100) -> close
    let ring = [(0, 0), (100, 0), (50, 100), (0, 0)];
    let mut src = Vec::new();
    encode_polygon(&mut src, &[&ring]);

    let mut dest = Vec::new();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    append_geometry(&mut dest, &src, &mut cx, &mut cy);
    // ClosePath does not move the cursor (MVT spec 4.3.3.3): it stays at
    // the last LineTo vertex (50,100).
    assert_eq!(cx, 50);
    assert_eq!(cy, 100);
}

#[test]
fn append_rebases_the_second_polygon_from_the_last_vertex() {
    // Polygon 1: square at (0,0)
    let ring1 = [(0, 0), (10, 0), (10, 10), (0, 10), (0, 0)];
    let mut src1 = Vec::new();
    encode_polygon(&mut src1, &[&ring1]);

    // Polygon 2: square at (100,100)
    let ring2 = [(100, 100), (110, 100), (110, 110), (100, 110), (100, 100)];
    let mut src2 = Vec::new();
    encode_polygon(&mut src2, &[&ring2]);

    let mut dest = Vec::new();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    append_geometry(&mut dest, &src1, &mut cx, &mut cy);
    // Cursor stays at ring1's last LineTo vertex = (0,10)
    assert_eq!(cx, 0);
    assert_eq!(cy, 10);
    append_geometry(&mut dest, &src2, &mut cx, &mut cy);
    // Cursor stays at ring2's last LineTo vertex = (100,110)
    assert_eq!(cx, 100);
    assert_eq!(cy, 110);

    // Decode and verify all absolute positions are correct
    let coords = decode_positions(&dest);
    // ring1: MoveTo(0,0), LineTo(10,0), LineTo(10,10), LineTo(0,10)
    // ring2: MoveTo(100,100), LineTo(110,100), LineTo(110,110), LineTo(100,110)
    assert_eq!(coords[0], (0, 0));
    assert_eq!(coords[1], (10, 0));
    assert_eq!(coords[4], (100, 100));
    assert_eq!(coords[5], (110, 100));
}

/// Regression test: appending a multi-ring polygon (exterior + hole) as a
/// single source geometry. Both encoder and decoder must use MVT-spec cursor
/// semantics (ClosePath does not move the cursor); the hole's MoveTo delta is
/// relative to the exterior's LAST LineTo vertex. The historical bug encoded
/// the delta relative to the exterior's MoveTo, displacing every ring after
/// the first in spec-compliant decoders (MapLibre).
#[test]
fn append_preserves_hole_coordinates_after_close_path() {
    // Exterior ring: (100,100) -> (200,100) -> (200,200) -> (100,200) -> close
    // Hole ring:     (120,120) -> (180,120) -> (180,180) -> (120,180) -> close
    let ext = [(100, 100), (200, 100), (200, 200), (100, 200), (100, 100)];
    let hole = [(120, 120), (180, 120), (180, 180), (120, 180), (120, 120)];
    let mut src = Vec::new();
    encode_polygon(&mut src, &[&ext, &hole]);

    let mut dest = Vec::new();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    append_geometry(&mut dest, &src, &mut cx, &mut cy);

    // Decode and verify all absolute coords
    let coords = decode_positions(&dest);
    // Exterior: (100,100), (200,100), (200,200), (100,200)
    assert_eq!(coords[0], (100, 100), "ext vertex 0");
    assert_eq!(coords[1], (200, 100), "ext vertex 1");
    assert_eq!(coords[2], (200, 200), "ext vertex 2");
    assert_eq!(coords[3], (100, 200), "ext vertex 3");
    // Hole: (120,120), (180,120), (180,180), (120,180)
    assert_eq!(coords[4], (120, 120), "hole vertex 0");
    assert_eq!(coords[5], (180, 120), "hole vertex 1");
    assert_eq!(coords[6], (180, 180), "hole vertex 2");
    assert_eq!(coords[7], (120, 180), "hole vertex 3");
}

/// Regression test: merge two polygon features that each have multi-ring
/// geometry. Verifies the full merge pipeline produces correct coordinates.
#[test]
fn merge_preserves_absolute_coordinates_of_polygon_exteriors_and_holes() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("ocean".into()));

    // Feature 1: exterior + hole
    let ext1 = [(0, 0), (1000, 0), (1000, 1000), (0, 1000), (0, 0)];
    let hole1 = [(100, 100), (900, 100), (900, 900), (100, 900), (100, 100)];
    let mut geom1 = Vec::new();
    encode_polygon(&mut geom1, &[&ext1, &hole1]);
    layer.add_feature(Feature {
        id: Some(1),
        geom_type: GeomType::Polygon,
        geometry: geom1,
        tags: vec![(ki, vi)],
    });

    // Feature 2: exterior + hole at different location
    let ext2 = [
        (2000, 2000),
        (3000, 2000),
        (3000, 3000),
        (2000, 3000),
        (2000, 2000),
    ];
    let hole2 = [
        (2100, 2100),
        (2900, 2100),
        (2900, 2900),
        (2100, 2900),
        (2100, 2100),
    ];
    let mut geom2 = Vec::new();
    encode_polygon(&mut geom2, &[&ext2, &hole2]);
    layer.add_feature(Feature {
        id: Some(2),
        geom_type: GeomType::Polygon,
        geometry: geom2,
        tags: vec![(ki, vi)],
    });

    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);

    assert_eq!(layer.features().len(), 1, "should merge into 1 feature");
    let coords = decode_positions(&layer.features()[0].geometry);

    // All coordinates must be within the expected range [0, 3000]
    for (i, &(x, y)) in coords.iter().enumerate() {
        assert!((0..=3000).contains(&x), "coord {i}: x={x} out of range");
        assert!((0..=3000).contains(&y), "coord {i}: y={y} out of range");
    }

    // Verify specific coordinates from both features
    // Feature 1 exterior
    assert_eq!(coords[0], (0, 0));
    assert_eq!(coords[1], (1000, 0));
    assert_eq!(coords[2], (1000, 1000));
    assert_eq!(coords[3], (0, 1000));
    // Feature 1 hole
    assert_eq!(coords[4], (100, 100));
    assert_eq!(coords[5], (900, 100));
    // Feature 2 exterior
    assert_eq!(coords[8], (2000, 2000));
    assert_eq!(coords[9], (3000, 2000));
    // Feature 2 hole
    assert_eq!(coords[12], (2100, 2100));
    assert_eq!(coords[13], (2900, 2100));
}

// -----------------------------------------------------------------------
// merge_same_attr_geometries tests
// -----------------------------------------------------------------------

#[test]
fn merge_leaves_an_empty_layer_empty() {
    let mut layer = LayerBuilder::new("test");
    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);
    assert_eq!(layer.features().len(), 0);
}

#[test]
fn merge_keeps_a_single_feature() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("motorway".into()));
    let mut geom = Vec::new();
    encode_linestring(&mut geom, &[(0, 0), (10, 10)]);
    layer.add_feature(Feature {
        id: Some(1),
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(ki, vi)],
    });
    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);
    assert_eq!(layer.features().len(), 1);
}

#[test]
fn merge_joins_matching_line_features_and_clears_the_id() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("residential".into()));

    let mut geom1 = Vec::new();
    encode_linestring(&mut geom1, &[(0, 0), (10, 10)]);
    layer.add_feature(Feature {
        id: Some(1),
        geom_type: GeomType::LineString,
        geometry: geom1,
        tags: vec![(ki, vi)],
    });

    let mut geom2 = Vec::new();
    encode_linestring(&mut geom2, &[(20, 20), (30, 30)]);
    layer.add_feature(Feature {
        id: Some(2),
        geom_type: GeomType::LineString,
        geometry: geom2,
        tags: vec![(ki, vi)],
    });

    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);

    // Should merge into 1 feature
    assert_eq!(layer.features().len(), 1);
    // Merged feature should have no ID
    assert_eq!(layer.features()[0].id, None);
    // Geometry should contain both linestrings
    let coords = decode_positions(&layer.features()[0].geometry);
    assert_eq!(coords.len(), 4); // 2 points from each linestring
    assert_eq!(coords[0], (0, 0));
    assert_eq!(coords[1], (10, 10));
    assert_eq!(coords[2], (20, 20));
    assert_eq!(coords[3], (30, 30));
}

#[test]
fn merge_keeps_differently_tagged_lines_separate() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let v1 = layer.intern_value(Value::String("residential".into()));
    let v2 = layer.intern_value(Value::String("motorway".into()));

    let mut geom1 = Vec::new();
    encode_linestring(&mut geom1, &[(0, 0), (10, 10)]);
    layer.add_feature(Feature {
        id: Some(1),
        geom_type: GeomType::LineString,
        geometry: geom1,
        tags: vec![(ki, v1)],
    });

    let mut geom2 = Vec::new();
    encode_linestring(&mut geom2, &[(20, 20), (30, 30)]);
    layer.add_feature(Feature {
        id: Some(2),
        geom_type: GeomType::LineString,
        geometry: geom2,
        tags: vec![(ki, v2)],
    });

    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);

    // Different attrs -> no merge
    assert_eq!(layer.features().len(), 2);
}

#[test]
fn merge_leaves_matching_points_separate() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("city".into()));

    let mut geom1 = Vec::new();
    encode_point(&mut geom1, 10, 20);
    layer.add_feature(Feature {
        id: Some(1),
        geom_type: GeomType::Point,
        geometry: geom1,
        tags: vec![(ki, vi)],
    });

    let mut geom2 = Vec::new();
    encode_point(&mut geom2, 30, 40);
    layer.add_feature(Feature {
        id: Some(2),
        geom_type: GeomType::Point,
        geometry: geom2,
        tags: vec![(ki, vi)],
    });

    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);

    // Points are explicitly skipped
    assert_eq!(layer.features().len(), 2);
}

#[test]
fn merge_keeps_geometry_types_separate() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("residential".into()));

    // A linestring
    let mut geom1 = Vec::new();
    encode_linestring(&mut geom1, &[(0, 0), (10, 10)]);
    layer.add_feature(Feature {
        id: Some(1),
        geom_type: GeomType::LineString,
        geometry: geom1,
        tags: vec![(ki, vi)],
    });

    // A polygon with same attrs
    let ring = [(0, 0), (10, 0), (10, 10), (0, 0)];
    let mut geom2 = Vec::new();
    encode_polygon(&mut geom2, &[&ring]);
    layer.add_feature(Feature {
        id: Some(2),
        geom_type: GeomType::Polygon,
        geometry: geom2,
        tags: vec![(ki, vi)],
    });

    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);

    // Different geom types -> no merge (even with same tags)
    assert_eq!(layer.features().len(), 2);
}

#[test]
fn merge_keeps_all_vertices_in_a_three_feature_run() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("path".into()));

    for i in 0..3 {
        let mut geom = Vec::new();
        let base = i * 100;
        encode_linestring(&mut geom, &[(base, base), (base + 10, base + 10)]);
        layer.add_feature(Feature {
            #[allow(clippy::cast_sign_loss)]
            id: Some(i as u64),
            geom_type: GeomType::LineString,
            geometry: geom,
            tags: vec![(ki, vi)],
        });
    }

    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);

    // 3 features -> 1 merged feature
    assert_eq!(layer.features().len(), 1);
    let coords = decode_positions(&layer.features()[0].geometry);
    assert_eq!(coords.len(), 6); // 2 points x 3 linestrings
}

#[test]
fn merged_feature_gets_an_exact_size_copy_of_scratch() {
    let mut layer = LayerBuilder::new("test");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("residential".into()));

    for i in 0..3 {
        let mut geom = Vec::new();
        encode_linestring(&mut geom, &[(i * 10, 0), (i * 10 + 5, 5)]);
        layer.add_feature(Feature {
            #[allow(clippy::cast_sign_loss)]
            id: Some(i as u64),
            geom_type: GeomType::LineString,
            geometry: geom,
            tags: vec![(ki, vi)],
        });
    }

    let mut scratch = MergeScratch::new();
    layer.merge_same_attr_geometries(&mut scratch);

    // The merged stream is copied out of scratch, not swapped: scratch keeps
    // its capacity for the tile's later runs, and the primary holds an
    // exact-size copy. Secondaries are gone.
    assert_eq!(layer.features().len(), 1);
    let merged = &layer.features()[0].geometry;
    assert_eq!(merged.capacity(), merged.len());
    assert_eq!(&scratch.geom, merged);
}

// -----------------------------------------------------------------------
// Line merging tests
// -----------------------------------------------------------------------

/// Helper: decode a merged feature's geometry back to segments.
fn decode_segments(geom: &[u32]) -> Vec<Vec<(i32, i32)>> {
    let mut segments = Vec::new();
    decode_line_segments(geom, &mut segments);
    into_coordinates(segments)
}

/// Helper: build a multi-linestring geometry from segments.
fn build_multi_line(segments: &[&[(i32, i32)]]) -> Vec<u32> {
    let mut buf = Vec::new();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    for seg in segments {
        if seg.len() < 2 {
            continue;
        }
        buf.push(command(1, 1));
        buf.push(zigzag(seg[0].0 - cx));
        buf.push(zigzag(seg[0].1 - cy));
        cx = seg[0].0;
        cy = seg[0].1;
        let lineto_pos = buf.len();
        buf.push(0);
        let mut count = 0u32;
        for &(x, y) in &seg[1..] {
            buf.push(zigzag(x - cx));
            buf.push(zigzag(y - cy));
            cx = x;
            cy = y;
            count += 1;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            buf[lineto_pos] = command(2, count);
        }
    }
    buf
}

#[test]
fn line_merge_joins_at_degree_two() {
    // A(0,0)->B(10,10) + B(10,10)->C(20,0): B is degree-2, should merge.
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    let geom = build_multi_line(&[&[(0, 0), (10, 10)], &[(10, 10), (20, 0)]]);
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    let segs = decode_segments(&layer.features()[0].geometry);
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0], vec![(0, 0), (10, 10), (20, 0)]);
}

#[test]
fn line_merge_reverses_a_segment_to_join_it() {
    // A->B + C->B: second segment needs reversal to connect.
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    let geom = build_multi_line(&[&[(0, 0), (10, 10)], &[(20, 0), (10, 10)]]);
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    let segs = decode_segments(&layer.features()[0].geometry);
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0], vec![(0, 0), (10, 10), (20, 0)]);
}

#[test]
fn line_merge_stops_at_a_degree_three_junction() {
    // A->B, B->C, B->D: B is degree-3 (junction), should NOT merge through B.
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    let geom = build_multi_line(&[
        &[(0, 0), (10, 10)],
        &[(10, 10), (20, 0)],
        &[(10, 10), (20, 20)],
    ]);
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    let segs = decode_segments(&layer.features()[0].geometry);
    assert_eq!(segs.len(), 3, "junction should prevent any merging");
}

#[test]
fn line_merge_preserves_single_segment_commands() {
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    let mut geom = Vec::new();
    encode_linestring(&mut geom, &[(0, 0), (10, 10), (20, 0)]);
    let original = geom.clone();
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    assert_eq!(layer.features()[0].geometry, original);
}

#[test]
fn line_merge_closes_a_cycle() {
    // A->B->C->A forms a closed loop (pure cycle).
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    let geom = build_multi_line(&[
        &[(0, 0), (10, 0)],
        &[(10, 0), (10, 10)],
        &[(10, 10), (0, 0)],
    ]);
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    let segs = decode_segments(&layer.features()[0].geometry);
    assert_eq!(segs.len(), 1, "cycle should merge into one linestring");
    // Closed: first == last
    assert_eq!(segs[0].first(), segs[0].last());
    assert_eq!(segs[0].len(), 4);
}

#[test]
fn line_merge_skips_polygon_features() {
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    let mut geom = Vec::new();
    encode_polygon(&mut geom, &[&[(0, 0), (10, 0), (10, 10), (0, 10), (0, 0)]]);
    let original = geom.clone();
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::Polygon,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    assert_eq!(
        layer.features()[0].geometry,
        original,
        "polygon should be untouched"
    );
}

#[test]
fn line_merge_joins_every_segment_in_a_chain() {
    // A->B->C->D: all interior nodes degree-2, should merge into one.
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    let geom = build_multi_line(&[
        &[(0, 0), (10, 0)],
        &[(10, 0), (20, 10)],
        &[(20, 10), (30, 0)],
    ]);
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    let segs = decode_segments(&layer.features()[0].geometry);
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0], vec![(0, 0), (10, 0), (20, 10), (30, 0)]);
}

#[test]
fn line_merge_is_independent_of_input_order() {
    // Same logical segments in different input orders should produce
    // identical encoded geometry.
    let order_a = build_multi_line(&[&[(0, 0), (10, 0)], &[(10, 0), (20, 0)], &[(20, 0), (30, 0)]]);
    let order_b = build_multi_line(&[&[(20, 0), (30, 0)], &[(0, 0), (10, 0)], &[(10, 0), (20, 0)]]);
    let order_c = build_multi_line(&[&[(10, 0), (20, 0)], &[(20, 0), (30, 0)], &[(0, 0), (10, 0)]]);

    let mut results = Vec::new();
    for geom in [order_a, order_b, order_c] {
        let mut layer = LayerBuilder::new("test");
        let k = layer.intern_key("k");
        let v = layer.intern_value(Value::String("v".into()));
        layer.add_feature(Feature {
            id: None,
            geom_type: GeomType::LineString,
            geometry: geom,
            tags: vec![(k, v)],
        });
        let mut scratch = LineMergeScratch::new();
        layer.merge_connected_lines(&mut scratch);
        results.push(layer.features()[0].geometry.clone());
    }
    assert_eq!(results[0], results[1], "order A vs B should match");
    assert_eq!(results[1], results[2], "order B vs C should match");
}

#[test]
fn line_merge_keeps_a_self_loop_separate_from_an_incoming_segment() {
    // Segment A->A (self-loop) at point (10,10), plus B->(10,10):
    // The self-loop contributes degree 2 at (10,10) but both ends are
    // the same segment - should not merge B through it.
    let geom = build_multi_line(&[
        &[(10, 10), (20, 20), (10, 10)], // self-loop
        &[(0, 0), (10, 10)],
    ]);
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    let segs = decode_segments(&layer.features()[0].geometry);
    // Self-loop and the other segment should remain separate.
    assert_eq!(segs.len(), 2, "self-loop should prevent merging");
}

// Parallel-edge deduplication

/// True when a sub-line equals its own reverse (the fabricated-spike shape).
fn is_palindrome(line: &[(i32, i32)]) -> bool {
    let n = line.len();
    (0..n).all(|i| line[i] == line[n - 1 - i])
}

fn merged_segments(geom: Vec<u32>) -> Vec<Vec<(i32, i32)>> {
    let mut layer = LayerBuilder::new("test");
    let k = layer.intern_key("k");
    let v = layer.intern_value(Value::String("v".into()));
    layer.add_feature(Feature {
        id: None,
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(k, v)],
    });
    let mut scratch = LineMergeScratch::new();
    layer.merge_connected_lines(&mut scratch);
    decode_segments(&layer.features()[0].geometry)
}

#[test]
fn line_merge_drops_a_duplicate_at_a_junction() {
    // Two identical A->B segments plus a third A->C segment: A is a junction
    // (degree 3 before dedup), B is degree-2. Dedup collapses the duplicate so
    // no out-and-back spike can form.
    let geom = build_multi_line(&[&[(0, 0), (10, 0)], &[(0, 0), (10, 0)], &[(0, 0), (0, 10)]]);
    let segs = merged_segments(geom);
    assert_eq!(
        segs.len(),
        1,
        "duplicate must be dropped, distinct chain kept"
    );
    assert!(
        !segs.iter().any(|s| is_palindrome(s)),
        "no sub-line may equal its own reverse, got {segs:?}"
    );
}

#[test]
fn line_merge_collapses_an_isolated_duplicate_pair() {
    // Two identical A->B segments and nothing else: both endpoints degree-2,
    // the pass-2 cycle route that previously fabricated [A,B,A]. Dedup leaves a
    // single segment.
    let geom = build_multi_line(&[&[(0, 0), (10, 0)], &[(0, 0), (10, 0)]]);
    let segs = merged_segments(geom);
    assert_eq!(segs.len(), 1);
    assert!(
        !is_palindrome(&segs[0]),
        "duplicate pair must not palindrome"
    );
    assert_eq!(segs[0], vec![(0, 0), (10, 0)]);
}

#[test]
fn line_merge_drops_a_reversed_duplicate() {
    // A->B and B->A describe the same edge; canonicalization drops one.
    let geom = build_multi_line(&[&[(0, 0), (10, 0)], &[(10, 0), (0, 0)]]);
    let segs = merged_segments(geom);
    assert_eq!(segs.len(), 1, "reversed duplicate must collapse to one");
    assert!(!is_palindrome(&segs[0]));
}

#[test]
fn line_merge_keeps_distinct_arcs_with_shared_endpoints() {
    // Two DIFFERENT arcs sharing only endpoints A and B: not duplicates, so
    // both survive and merge into a valid (non-palindrome) loop.
    let geom = build_multi_line(&[&[(0, 0), (5, 5), (10, 0)], &[(0, 0), (5, -5), (10, 0)]]);
    let segs = merged_segments(geom);
    assert_eq!(
        segs.len(),
        1,
        "distinct coincident arcs merge into one loop"
    );
    assert!(!is_palindrome(&segs[0]));
    let flat: Vec<(i32, i32)> = segs[0].clone();
    assert!(
        flat.contains(&(5, 5)) && flat.contains(&(5, -5)),
        "both arcs retained"
    );
}

// --- Clip boundary joins and the merge invariant checker ------------------

fn lines(raw: &[&[(i32, i32)]]) -> Vec<Vec<(i32, i32)>> {
    raw.iter().map(|line| line.to_vec()).collect()
}

fn into_coordinates(lines: Vec<Vec<IntPoint>>) -> Vec<Vec<(i32, i32)>> {
    lines
        .into_iter()
        .map(|line| line.into_iter().map(|point| (point.x, point.y)).collect())
        .collect()
}

fn into_points(lines: &[Vec<(i32, i32)>]) -> Vec<Vec<IntPoint>> {
    lines
        .iter()
        .map(|line| line.iter().copied().map(IntPoint::from).collect())
        .collect()
}

/// Check a fabricated chain using the same coordinates as its decoded output.
fn check_raw_merge(
    input: &[Vec<(i32, i32)>],
    retained: &[Vec<(i32, i32)>],
    merged: &[Vec<(i32, i32)>],
    witness: &[(usize, bool)],
    chain_ends: &[usize],
) -> Result<(), line_merge::MergeViolation> {
    let merged = into_points(merged);
    line_merge::check_merge(
        &into_points(input),
        &into_points(retained),
        &merged,
        &merged,
        witness,
        chain_ends,
    )
}

fn run_merge(input: &[Vec<IntPoint>]) -> (Vec<Vec<IntPoint>>, line_merge::LineMergeBuffers) {
    let mut retained = input.to_vec();
    let mut buffers = line_merge::LineMergeBuffers::default();
    line_merge::merge_line_segments(&mut retained, &mut buffers);
    (retained, buffers)
}

/// Runs the real merger on raw pieces and asserts the invariant checker
/// accepts what it did. Returns the merged chains.
fn merge_checked(input: &[Vec<(i32, i32)>]) -> Vec<Vec<(i32, i32)>> {
    let input = into_points(input);
    let (retained, buffers) = run_merge(&input);
    line_merge::check_merge(
        &input,
        &retained,
        &buffers.merged,
        &buffers.merged,
        &buffers.witness,
        &buffers.chain_ends,
    )
    .expect("merger output passes its own checker");
    into_coordinates(buffers.merged)
}

#[test]
fn clip_boundary_matches_the_line_clip_contract() {
    use crate::geometry::OSM_GRID;
    use crate::geometry::line::{clip::for_each_piece, tile::localize_piece};
    use crate::geometry::poly::IntPoint;

    let mut piece = Vec::new();
    let mut tile = Vec::new();
    for z in 0..=crate::tiling::MAX_ZOOM {
        let cell = OSM_GRID.cell(z, 0, 0).expect("first tile");
        let rect = OSM_GRID.buffered_rect(cell);
        let edge = [
            IntPoint::new(rect.min_x() - 1, 0),
            IntPoint::new(rect.max_x() + 1, 1),
        ];
        for_each_piece(&edge, rect, &mut piece, |run| {
            localize_piece(run, cell, &mut tile);
        });
        assert_eq!((tile[0].0, tile[1].0), line_merge::TEST_CLIP_BOUNDARY);
    }
}

/// Norway z13/4319/2421, boundaries: two distinct admin-4 ways, decoded from
/// the pre-assembly sort records. Neither retraces; both leave the tile
/// through the same quantized point (1565,4224).
fn norway_z13_pair() -> Vec<Vec<(i32, i32)>> {
    lines(&[
        &[
            (1565, 4224),
            (1652, 4051),
            (2304, 3749),
            (2423, 3777),
            (2506, 3941),
            (2793, 4224),
        ],
        &[
            (1565, 4224),
            (1652, 4051),
            (2336, 3745),
            (2423, 3777),
            (2506, 3941),
            (2787, 4224),
        ],
    ])
}

/// Norway z12/2159/1211: the same two ways, meeting at (3275,-128).
fn norway_z12_pair() -> Vec<Vec<(i32, i32)>> {
    lines(&[
        &[(3275, -128), (3301, -77), (3551, 170)],
        &[(3275, -128), (3301, -77), (3625, 248)],
    ])
}

#[test]
fn norway_pairs_stay_separate_through_the_clip_boundary() {
    for input in [norway_z13_pair(), norway_z12_pair()] {
        let merged = merge_checked(&input);
        assert_eq!(
            merged.len(),
            2,
            "two clipped pieces must not be spliced: {merged:?}"
        );
        assert!(merged.iter().all(|line| !is_palindrome(line)));
        let mut got = merged.clone();
        let mut want = input.clone();
        got.sort();
        want.sort();
        assert_eq!(got, want, "pieces pass through unchanged");
    }
}

#[test]
fn checker_rejects_a_splice_through_the_clip_boundary() {
    // What the merger did before the fix: enter piece 0 reversed from its far
    // end, arrive at (1565,4224), continue into piece 1. Every edge is
    // conserved, so only the forbidden-continuation check can see it.
    let input = norway_z13_pair();
    let mut spliced: Vec<(i32, i32)> = input[0].iter().rev().copied().collect();
    spliced.extend_from_slice(&input[1][1..]);
    let witness = [(0, true), (1, false)];
    let violation = check_raw_merge(&input, &input, &[spliced], &witness, &[2])
        .expect_err("a join through the clip boundary must be rejected");
    assert!(matches!(
        violation,
        crate::geometry::line_merge::MergeViolation::ClipBoundary { .. }
    ));
}

#[test]
fn checker_rejects_out_and_back_chains_from_duplicate_segments() {
    // The historical merger kept duplicate pieces and walked them into an
    // out-and-back. Pass-1 route: J=(0,0) is a junction, E=(10,0) degree 2.
    let input = lines(&[&[(0, 0), (10, 0)], &[(0, 0), (10, 0)], &[(0, 0), (0, 10)]]);
    let palindrome = vec![(0, 0), (10, 0), (0, 0)];
    let old = [palindrome.clone(), vec![(0, 0), (0, 10)]];
    let violation = check_raw_merge(
        &input,
        &input,
        &old,
        &[(0, false), (1, true), (2, false)],
        &[2, 3],
    )
    .expect_err("the fabricated spike must be rejected");
    assert!(matches!(
        violation,
        crate::geometry::line_merge::MergeViolation::Consumption { .. }
    ));

    // Pass-2 route: an isolated duplicate pair, both endpoints degree 2.
    let input = lines(&[&[(0, 0), (10, 0)], &[(0, 0), (10, 0)]]);
    check_raw_merge(
        &input,
        &input,
        &[palindrome],
        &[(0, false), (1, true)],
        &[2],
    )
    .expect_err("the pass-2 fabricated spike must be rejected");
}

#[test]
fn checker_rejects_a_chain_with_a_missing_edge() {
    // The real witness describes a complete chain, so a shortened chain
    // should fail witness reconstruction.
    let input = into_points(&lines(&[&[(0, 0), (10, 0)], &[(10, 0), (20, 0)]]));
    let (retained, buffers) = run_merge(&input);
    line_merge::check_merge(
        &input,
        &retained,
        &buffers.merged,
        &buffers.merged,
        &buffers.witness,
        &buffers.chain_ends,
    )
    .expect("real merge is valid");
    let truncated = vec![vec![IntPoint::new(0, 0), IntPoint::new(10, 0)]];
    let result = line_merge::check_merge(
        &input,
        &retained,
        &truncated,
        &truncated,
        &buffers.witness,
        &buffers.chain_ends,
    );
    assert!(matches!(
        result,
        Err(crate::geometry::line_merge::MergeViolation::Reconstruction { .. })
    ));
}

#[test]
fn interior_touch_of_the_clip_boundary_is_not_a_splice() {
    // L1 touches the boundary at an interior vertex P while L2 ends there:
    // a coordinate coincidence, not a join. Nothing merges and nothing fires.
    let p = (2000, 4224);
    let input = lines(&[&[(1900, 4100), p, (2100, 4100)], &[p, (2000, 4000)]]);
    let merged = merge_checked(&input);
    assert_eq!(merged.len(), 2, "{merged:?}");
}

#[test]
fn interior_join_between_boundary_pieces_survives() {
    // B->A and B->C with A and C on the boundary: B is an ordinary degree-2
    // interior join and must still merge, into one chain from A to C.
    let a = (-128, 500);
    let b = (300, 520);
    let c = (4224, 600);
    let input = lines(&[&[b, a], &[b, c]]);
    let merged = merge_checked(&input);
    assert_eq!(merged.len(), 1, "{merged:?}");
    assert_eq!(merged[0], vec![a, b, c]);
}

#[test]
fn boundary_endpoint_of_degree_two_still_starts_a_chain() {
    // A chain A-B-C whose end C is shared with a second chain C-D-E, C on
    // the boundary: both chains must come out whole, split only at C.
    let c = (4224, 800);
    let input = lines(&[
        &[(100, 100), (200, 200)],
        &[(200, 200), c],
        &[c, (300, 900)],
        &[(300, 900), (100, 1000)],
    ]);
    let merged = merge_checked(&input);
    assert_eq!(merged.len(), 2, "{merged:?}");
    // Chain orientation follows the sorted start points; compare undirected.
    let has = |want: &[(i32, i32)]| {
        let reversed: Vec<(i32, i32)> = want.iter().rev().copied().collect();
        merged.iter().any(|line| line == want || *line == reversed)
    };
    assert!(has(&[(100, 100), (200, 200), c]), "{merged:?}");
    assert!(has(&[c, (300, 900), (100, 1000)]), "{merged:?}");
}

#[test]
fn singleton_line_splits_only_over_the_vertex_cap() {
    let cap = line_merge::MAX_LINE_VERTICES;
    let points: Vec<_> = (0..=i32::try_from(cap).expect("vertex cap fits i32"))
        .map(|i| IntPoint::new(100 + i % 2, 100 + i / 2))
        .collect();
    for len in [cap - 1, cap, cap + 1] {
        let mut geometry = Vec::new();
        encode_line_segments(std::iter::once(&points[..len]), &mut geometry);
        let mut layer = LayerBuilder::new("lines");
        layer.add_feature(Feature {
            id: Some(1),
            geom_type: GeomType::LineString,
            geometry: geometry.clone(),
            tags: Vec::new(),
        });
        layer.merge_connected_lines(&mut LineMergeScratch::new());
        let feature = &layer.features()[0];
        assert_eq!(feature.id, Some(1));
        if len <= cap {
            assert_eq!(feature.geometry, geometry);
        } else {
            let mut decoded = Vec::new();
            decode_line_segments(&feature.geometry, &mut decoded);
            assert_eq!(
                decoded,
                vec![points[..cap].to_vec(), points[cap - 1..].to_vec()]
            );
        }
    }
}

#[test]
fn line_deltas_at_i32_limits_roundtrip() {
    let segments = vec![
        vec![IntPoint::new(i32::MIN, i32::MAX), IntPoint::new(-1, 0)],
        vec![IntPoint::new(0, -1), IntPoint::new(i32::MAX, i32::MIN)],
    ];
    let mut encoded = Vec::new();
    encode_line_segments(segments.iter().map(Vec::as_slice), &mut encoded);
    let mut decoded = Vec::new();
    decode_line_segments(&encoded, &mut decoded);
    assert_eq!(decoded, segments);
}

#[test]
fn overflowing_line_deltas_are_rejected() {
    for axis in 0..2 {
        for (start, end) in [(i32::MIN, i32::MAX), (i32::MAX, i32::MIN)] {
            let point = |v| {
                if axis == 0 {
                    IntPoint::new(v, 0)
                } else {
                    IntPoint::new(0, v)
                }
            };
            for segments in [
                vec![vec![point(start), point(end)]],
                vec![vec![point(0), point(start)], vec![point(end), point(0)]],
            ] {
                let result = std::panic::catch_unwind(|| {
                    encode_line_segments(segments.iter().map(Vec::as_slice), &mut Vec::new());
                });
                assert!(
                    result.is_err(),
                    "axis {axis}, {start} to {end}: {segments:?}"
                );
            }
        }
    }
}
