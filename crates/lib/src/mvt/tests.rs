use super::fixture::{parse_fixture_tile, parse_single_layer_single_feature};
use super::*;
use crate::geometry::line_merge::LineMergeBuffers;
use crate::geometry::poly::polygon::RingRole;
use crate::geometry::tile_geom::{LineEnds, TileGeomBuf};
use crate::shortbread::Layer;
use crate::tile_model::compile_layer;
use crate::wire_format::{FeatureRecord, encode_feature};

#[test]
fn varints_use_base_128_continuation_bytes() {
    use protohoggr::encode_varint;

    let mut buf = Vec::new();
    encode_varint(&mut buf, 0);
    assert_eq!(buf, [0]);

    buf.clear();
    encode_varint(&mut buf, 1);
    assert_eq!(buf, [1]);

    buf.clear();
    encode_varint(&mut buf, 127);
    assert_eq!(buf, [127]);

    buf.clear();
    encode_varint(&mut buf, 128);
    assert_eq!(buf, [0x80, 0x01]);

    buf.clear();
    encode_varint(&mut buf, 300);
    assert_eq!(buf, [0xAC, 0x02]);
}

#[test]
fn point_encodes_as_one_move_to() {
    let mut geometry = TileGeomBuf::default();
    geometry.point((25, 17));
    let cmds = view_words(geometry.view());
    assert_eq!(
        cmds,
        vec![
            9,  // MoveTo, count=1
            50, // zigzag(25) = 50
            34, // zigzag(17) = 34
        ]
    );
}

#[test]
fn linestring_encodes_relative_vertex_deltas() {
    let coords = [(2, 1), (4, 3), (6, 5)];
    let mut geometry = TileGeomBuf::default();
    assert!(geometry.push_line(coords, LineEnds::default()));
    let cmds = view_words(geometry.view());
    assert_eq!(
        cmds,
        vec![
            9,  // MoveTo count=1
            4,  // zigzag(2)
            2,  // zigzag(1)
            18, // LineTo count=2
            4,  // zigzag(4-2=2)
            4,  // zigzag(3-1=2)
            4,  // zigzag(6-4=2)
            4,  // zigzag(5-3=2)
        ]
    );
}

#[test]
fn polygon_uses_close_path_for_the_repeated_vertex() {
    // Simple square: (0,0) -> (10,0) -> (10,10) -> (0,10) -> (0,0)
    let ring = [(0, 0), (10, 0), (10, 10), (0, 10), (0, 0)];
    let mut geometry = TileGeomBuf::default();
    assert!(geometry.push_ring(RingRole::Outer, &ring));
    let cmds = view_words(geometry.view());
    // MoveTo(0,0): cmd=9, zigzag(0)=0, zigzag(0)=0
    // LineTo 3 points: cmd=26
    //   delta(10,0): 20, 0
    //   delta(0,10): 0, 20
    //   delta(-10,0): 19, 0
    // ClosePath: cmd=15
    assert_eq!(cmds, vec![9, 0, 0, 26, 20, 0, 0, 20, 19, 0, 15]);
}

#[test]
fn nonempty_tile_starts_with_the_layer_field() {
    let mut layer = FixtureLayer::new("streets");
    let ki = layer.intern_key("kind");
    let vi = layer.intern_value(Value::String("motorway".into()));
    let mut geom = Vec::new();
    encode_linestring(&mut geom, &[(100, 200), (300, 400)]);
    layer.add_feature(FixtureFeature {
        id: Some(42),
        geom_type: GeomType::LineString,
        geometry: geom,
        tags: vec![(ki, vi)],
    });

    let buf = encode_tile(&[&layer]);
    assert!(!buf.is_empty());
    // Verify outer field tag: field 3, wire type 2
    assert_eq!(buf[0], (3 << 3) | 2);
}

#[test]
fn tile_with_only_empty_layers_encodes_to_empty_bytes() {
    let layer = FixtureLayer::new("empty");
    let buf = encode_tile(&[&layer]);
    assert!(buf.is_empty());
}

fn assert_matches_mvt_fixture(fixture_id: &str, geom_type: GeomType, geometry: &[u32]) {
    let geom = crate::test_support::typed_geometry(geom_type, geometry);
    let attrs = [
        1,
        crate::shortbread::AttrKey::Name as u8,
        0,
        5,
        0,
        b'w',
        b'o',
        b'r',
        b'l',
        b'd',
    ];
    let record = encode_feature(1, geom.view(), &attrs);
    let layer = compile_layer(
        Layer::Streets,
        std::iter::once((0, FeatureRecord::read(&record))),
        14,
        &mut LineMergeBuffers::default(),
    )
    .expect("valid fixture");
    let mut encoded = Vec::new();
    encode_tile_into(&mut encoded, &[&layer], &mut EncodeScratch::default());

    let expected: &[u8] = match fixture_id {
        "017" => include_bytes!("../../tests/fixtures/mvt_fixtures/017/tile.mvt"),
        "018" => include_bytes!("../../tests/fixtures/mvt_fixtures/018/tile.mvt"),
        "019" => include_bytes!("../../tests/fixtures/mvt_fixtures/019/tile.mvt"),
        "021" => include_bytes!("../../tests/fixtures/mvt_fixtures/021/tile.mvt"),
        "022" => include_bytes!("../../tests/fixtures/mvt_fixtures/022/tile.mvt"),
        _ => panic!("unknown fixture id: {fixture_id}"),
    };

    let expected_parsed = parse_single_layer_single_feature(expected)
        .unwrap_or_else(|e| panic!("fixture {fixture_id} parse failed: {e}"));
    let actual_parsed = parse_single_layer_single_feature(&encoded)
        .unwrap_or_else(|e| panic!("fixture {fixture_id} encoded parse failed: {e}"));

    // Upstream fixtures sometimes omit default-encoded fields like extent.
    assert_eq!(
        actual_parsed.layer_name,
        Layer::Streets.name(),
        "fixture {fixture_id} layer_name"
    );
    assert_eq!(
        actual_parsed.layer_version, expected_parsed.layer_version,
        "fixture {fixture_id} version"
    );
    assert_eq!(actual_parsed.key, "name", "fixture {fixture_id} key");
    assert_eq!(
        actual_parsed.string_value, expected_parsed.string_value,
        "fixture {fixture_id} value"
    );
    assert_eq!(
        actual_parsed.feature_id, expected_parsed.feature_id,
        "fixture {fixture_id} id"
    );
    assert_eq!(
        actual_parsed.feature_type, expected_parsed.feature_type,
        "fixture {fixture_id} type"
    );
    assert_eq!(
        actual_parsed.feature_tags, expected_parsed.feature_tags,
        "fixture {fixture_id} tags"
    );
    assert_eq!(
        actual_parsed.feature_geometry, expected_parsed.feature_geometry,
        "fixture {fixture_id} geometry"
    );

    // Our encoder always writes extent=4096 for spec compliance.
    assert_eq!(
        actual_parsed.layer_extent,
        Some(4096),
        "fixture {fixture_id} extent"
    );
}

#[test]
fn conformance_fixture_017_valid_point_geometry() {
    // mapbox/mvt-fixtures#017
    assert_matches_mvt_fixture("017", GeomType::Point, &[9, 50, 34]);
}

#[test]
fn conformance_fixture_018_valid_linestring_geometry() {
    // mapbox/mvt-fixtures#018
    assert_matches_mvt_fixture("018", GeomType::LineString, &[9, 4, 4, 18, 0, 16, 16, 0]);
}

#[test]
fn conformance_fixture_019_valid_polygon_geometry() {
    // mapbox/mvt-fixtures#019
    assert_matches_mvt_fixture(
        "019",
        GeomType::Polygon,
        &[9, 6, 12, 18, 10, 12, 24, 44, 15],
    );
}

#[test]
fn conformance_fixture_020_valid_multipoint_geometry() {
    // mapbox/mvt-fixtures#020
    let bytes = include_bytes!("../../tests/fixtures/mvt_fixtures/020/tile.mvt");
    let tile =
        crate::tile_detail::decode_detail_tile(bytes, crate::tile_detail::Strictness::Strict)
            .expect("read upstream multipoint tile");
    assert_eq!(
        tile.layers[0].features[0].components[0].rings[0]
            .points
            .len(),
        2
    );
}

#[test]
fn conformance_fixture_021_valid_multilinestring_geometry() {
    // mapbox/mvt-fixtures#021
    assert_matches_mvt_fixture(
        "021",
        GeomType::LineString,
        &[9, 4, 4, 18, 0, 16, 16, 0, 9, 17, 17, 10, 4, 8],
    );
}

#[test]
fn conformance_fixture_022_valid_multipolygon_geometry() {
    // mapbox/mvt-fixtures#022
    assert_matches_mvt_fixture(
        "022",
        GeomType::Polygon,
        &[
            9, 0, 0, 26, 20, 0, 0, 20, 19, 0, 15, 9, 22, 2, 26, 18, 0, 0, 18, 17, 0, 15, 9, 4, 13,
            26, 0, 8, 8, 0, 0, 7, 15,
        ],
    );
}

#[test]
fn encode_sorts_keys_alphabetically() {
    let mut layer = FixtureLayer::new("test");
    // Insert keys in reverse alphabetical order.
    let k_z = layer.intern_key("zoo");
    let k_a = layer.intern_key("alpha");
    let k_m = layer.intern_key("mid");
    let v = layer.intern_value(Value::String("x".to_string()));
    layer.add_feature(FixtureFeature {
        id: None,
        geom_type: GeomType::Point,
        geometry: vec![command(1, 1), zigzag(10), zigzag(20)],
        tags: vec![(k_z, v), (k_a, v), (k_m, v)],
    });
    let tile = encode_tile(&[&layer]);
    let parsed = parse_fixture_tile(&tile).expect("encoded tile parses");
    assert_eq!(parsed.layers[0].keys, vec!["alpha", "mid", "zoo"]);
}

#[test]
fn encode_sorts_values_by_type_then_content() {
    let mut layer = FixtureLayer::new("test");
    let k = layer.intern_key("k");
    // Insert values in mixed order: int, string, string, int.
    let v_i42 = layer.intern_value(Value::Int(42));
    let v_sb = layer.intern_value(Value::String("banana".to_string()));
    let v_sa = layer.intern_value(Value::String("apple".to_string()));
    let v_i1 = layer.intern_value(Value::Int(1));

    for v in [v_i42, v_sb, v_sa, v_i1] {
        layer.add_feature(FixtureFeature {
            id: None,
            geom_type: GeomType::Point,
            geometry: vec![command(1, 1), zigzag(10), zigzag(20)],
            tags: vec![(k, v)],
        });
    }
    let tile = encode_tile(&[&layer]);
    let parsed = parse_fixture_tile(&tile).expect("encoded tile parses");
    // Strings should come first (type 0), sorted alphabetically.
    // The parser puts all values into string_values (non-strings as "").
    assert_eq!(parsed.layers[0].string_values[0], "apple");
    assert_eq!(parsed.layers[0].string_values[1], "banana");
}

#[test]
fn encode_remaps_tag_indices_after_sort() {
    let mut layer = FixtureLayer::new("test");
    // Keys inserted as "z", "a". After sort: "a"=0, "z"=1.
    let k_z = layer.intern_key("z");
    let k_a = layer.intern_key("a");
    let v_x = layer.intern_value(Value::String("x".to_string()));
    let v_y = layer.intern_value(Value::String("y".to_string()));
    // Feature tags: z=y, a=x (using original indices).
    layer.add_feature(FixtureFeature {
        id: None,
        geom_type: GeomType::Point,
        geometry: vec![command(1, 1), zigzag(10), zigzag(20)],
        tags: vec![(k_z, v_y), (k_a, v_x)],
    });
    let tile = encode_tile(&[&layer]);
    let parsed = parse_fixture_tile(&tile).expect("encoded tile parses");
    assert_eq!(parsed.layers[0].keys, vec!["a", "z"]);
    assert_eq!(parsed.layers[0].string_values, vec!["x", "y"]);
    // Tags should be remapped: a(0)=x(0), z(1)=y(1).
    assert_eq!(parsed.layers[0].features[0].feature_tags, vec![1, 1, 0, 0]);
}

#[test]
fn encoded_key_and_value_remaps_cross_u16_boundary() {
    for count in [65_536_u32, 65_537] {
        let mut layer = FixtureLayer::new("wide");
        // Reverse insertion makes canonical indices differ from intern indices.
        for i in (0..count).rev() {
            let text = format!("entry_{i:05}");
            let key = layer.intern_key(&text);
            let value = layer.intern_string_value(&text);
            assert_eq!(key, count - 1 - i);
            assert_eq!(value, key);
        }
        for i in [0, 65_535, count - 1] {
            let text = format!("entry_{i:05}");
            let key = layer.intern_key(&text);
            // Exercise the owned string entry point against the borrowed map.
            let value = layer.intern_value(Value::String(text));
            layer.add_feature(FixtureFeature {
                id: Some(u64::from(i)),
                geom_type: GeomType::Point,
                geometry: vec![command(1, 1), 0, 0],
                tags: vec![(key, value)],
            });
        }
        let parsed = parse_fixture_tile(&encode_tile(&[&layer])).expect("encoded tile parses");
        let decoded = &parsed.layers[0];
        let count = usize::try_from(count).expect("fixture count fits usize");
        assert_eq!(decoded.keys.len(), count);
        assert_eq!(decoded.string_values.len(), count);
        for feature in &decoded.features {
            let i = u32::try_from(feature.feature_id.expect("feature has an id"))
                .expect("fixture id fits u32");
            assert_eq!(feature.feature_tags, vec![i, i]);
            let expected = format!("entry_{i:05}");
            let index = usize::try_from(i).expect("fixture index fits usize");
            assert_eq!(decoded.keys[index], expected);
            assert_eq!(decoded.string_values[index], expected);
        }
    }
}
