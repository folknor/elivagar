use super::*;
use crate::geometry::poly::frame::grid::Grid;
use crate::shortbread::{Attr, AttrValue};
use crate::sort::SortRecord;
use crate::test_support::decode_to_layer;
use smallvec::smallvec;
use std::borrow::Cow;

fn zxy(tile_id: TileId) -> (u8, u32, u32) {
    tile_id.coord()
}

#[test]
fn antimeridian_wrapped_line_emits_both_seam_tiles_without_duplicates() {
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let coords = vec![Point { x: 0.995, y: 0.25 }, Point { x: 1.005, y: 0.25 }];
    let ctx = EmitCtx {
        window: ZoomRange::new(1, 1).expect("z1 window"),
        fanout_caps: &[None; Layer::count()],
        polygon_simplify_factor: 1.0,
    };
    let mut records = Vec::new();
    emit_match(
        7001,
        FeatureGeometry::Way {
            coords: &coords,
            pins: &[],
            line_start_required: false,
            closed: false,
            crosses_seam: true,
            line: &mut LineEmitScratch::new(),
            polygon: &mut PolygonEmitScratch::new(),
            fanout: &mut FanoutStats::new(),
        },
        &m,
        &ctx,
        &mut records,
        &mut PointEmitScratch::new(),
    )
    .expect("emit seam-crossing line");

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
    let ctx = EmitCtx {
        window: ZoomRange::new(1, 1).expect("z1 window"),
        fanout_caps: &[None; Layer::count()],
        polygon_simplify_factor: 1.0,
    };
    let mut records = Vec::new();
    emit_match(
        7002,
        FeatureGeometry::Way {
            coords: &coords,
            pins: &[],
            line_start_required: false,
            closed: true,
            crosses_seam: true,
            line: &mut LineEmitScratch::new(),
            polygon: &mut PolygonEmitScratch::new(),
            fanout: &mut FanoutStats::new(),
        },
        &m,
        &ctx,
        &mut records,
        &mut PointEmitScratch::new(),
    )
    .expect("emit seam-crossing polygon");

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
    let components = [Component {
        polygon: normalized_fixture(&outer),
        pins: BasePins::default(),
    }];
    let ctx = EmitCtx {
        window: ZoomRange::new(1, 1).expect("z1 window"),
        fanout_caps: &[None; Layer::count()],
        polygon_simplify_factor: 1.0,
    };
    let mut records = Vec::new();
    emit_match(
        7003,
        FeatureGeometry::Area {
            components: &components,
            polygon: &mut MultipolygonEmitScratch::new(),
            fanout: &mut FanoutStats::new(),
        },
        &m,
        &ctx,
        &mut records,
        &mut PointEmitScratch::new(),
    )
    .expect("emit seam-crossing multipolygon");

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

fn test_layer_match(layer: Layer, geom_expect: GeomExpect) -> LayerMatch<'static> {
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
    let record = crate::wire_format::FeatureRecord::read(data).expect("valid feature");
    let words = mvt::view_words(record.geom);
    (
        record.id,
        record.geom.kind() as u8,
        u32::try_from(words.len()).expect("fixture count"),
    )
}

/// Decode the attribute count from a SortRecord's data payload.
fn decode_attr_count(data: &[u8]) -> u8 {
    let record = crate::wire_format::FeatureRecord::read(data).expect("valid feature");
    record.attrs.bytes()[0]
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
    let mut records = Vec::new();
    let mut scratch = PointEmitScratch::new();
    let count = emit_point_or_centroid(1, &[], None, &m, 0, 0, &mut records, &mut scratch);
    assert_eq!(count, 0);
    assert!(records.is_empty());
}

#[test]
fn point_record_preserves_id_geometry_and_tags() {
    let m = test_layer_match(Layer::Pois, GeomExpect::Point);
    let coords = [Point { x: 0.5, y: 0.5 }];
    let mut records = Vec::new();
    let mut scratch = PointEmitScratch::new();
    emit_point_or_centroid(42, &coords, None, &m, 0, 0, &mut records, &mut scratch);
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
        emit_point_or_centroid(42, ring, Some(&holes), &m, 0, 0, &mut records, &mut scratch);
        assert_eq!(records.len(), 1);
        let layer = decode_to_layer(&records[0].data);
        let points = decode_commands_to_abs_coords(&layer.features()[0].geometry);
        let expected = if use_surface {
            let snapped = geometry::multipolygon::LabelPolygon::snapped(ring, &holes);
            geometry::surface::point_on_surface_with_holes(&snapped.outer, &snapped.holes)
                .expect("surface point")
        } else {
            Point::new(0.5, 0.5)
        };
        assert_eq!(
            points,
            vec![localize_point(
                OSM_GRID.quantize_point(expected).expect("point in world"),
                0,
                0,
                0
            )]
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

/// One base-grid unit in normalized coordinates.
const BASE_UNIT: f64 = 1.0 / (1_u64 << 26) as f64;

fn unit_rect_ring(x0: f64, y0: f64, width_units: f64, height_units: f64) -> Vec<Point> {
    let (x1, y1) = (x0 + width_units * BASE_UNIT, y0 + height_units * BASE_UNIT);
    vec![
        Point::new(x0, y0),
        Point::new(x1, y0),
        Point::new(x1, y1),
        Point::new(x0, y1),
        Point::new(x0, y0),
    ]
}

fn emit_surface_label(ring: &[Point], z: u8) -> Vec<SortRecord> {
    let m = test_layer_match(Layer::Pois, GeomExpect::PolygonPointOnSurface);
    let mut records = Vec::new();
    let mut scratch = PointEmitScratch::new();
    emit_point_or_centroid(42, ring, None, &m, z, z, &mut records, &mut scratch);
    records
}

#[test]
fn surface_label_ignores_sub_unit_source_changes() {
    // Every scanline of a grid rectangle ties, so the first wins. Leaning the
    // right edge by a quarter unit makes the top scanline longest on the f64
    // source, a jump of four sixths of the height, yet the ring snaps to the
    // same grid rectangle.
    let ring = unit_rect_ring(0.5, 0.25, 1000.0, 600.0);
    let mut leaned = ring.clone();
    leaned[2].x += BASE_UNIT / 4.0;
    let raw_y = |r: &[Point]| {
        geometry::surface::point_on_surface(r)
            .expect("surface point")
            .y
    };
    assert!(
        (raw_y(&leaned) - raw_y(&ring)) > 300.0 * BASE_UNIT,
        "the f64 scan must jump"
    );

    let records = emit_surface_label(&ring, 14);
    assert_eq!(records.len(), 1);
    let leaned_records = emit_surface_label(&leaned, 14);
    assert_eq!(leaned_records.len(), 1);
    assert_eq!(records[0].key, leaned_records[0].key);
    assert_eq!(records[0].data, leaned_records[0].data);
}

#[test]
fn surface_label_survives_zero_net_area_bow_tie() {
    let (x, y, d) = (0.5, 0.25, 64.0 * BASE_UNIT);
    let bow_tie = [
        Point::new(x, y),
        Point::new(x + d, y + d),
        Point::new(x + d, y),
        Point::new(x, y + d),
        Point::new(x, y),
    ];
    assert_eq!(emit_surface_label(&bow_tie, 14).len(), 1);
}

#[test]
fn surface_label_keeps_wide_lifted_rings_outside_the_overlay_interval() {
    // The lift can carry a ring past the 16 worlds a base coordinate may
    // span; the snapped label input never refuses, only the wrapped point
    // is encoded.
    let mut ring = unit_rect_ring(0.1, 0.25, 0.0, 600.0);
    ring[1].x = 16.25;
    ring[2].x = 16.25;
    assert!(OSM_GRID.quantize_point(ring[1]).is_err());
    assert_eq!(emit_surface_label(&ring, 0).len(), 1);
}

#[test]
fn surface_label_drops_a_ring_that_collapses_on_the_grid() {
    let ring = unit_rect_ring(0.5, 0.25 + BASE_UNIT / 8.0, 1000.0, 0.125);
    assert!(geometry::surface::point_on_surface(&ring).is_some());
    assert!(emit_surface_label(&ring, 14).is_empty());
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
    let mut point_scratch = PointEmitScratch::new();
    let mut line = LineEmitScratch::new();
    let mut polygon = PolygonEmitScratch::new();
    let mut fanout = FanoutStats::new();
    let mut ids = Vec::new();
    for source in 0..3 {
        let geometry = match source {
            0 => FeatureGeometry::Node(&point),
            1 => FeatureGeometry::Way {
                coords: &outer,
                pins: &[],
                line_start_required: false,
                closed: true,
                crosses_seam: false,
                line: &mut line,
                polygon: &mut polygon,
                fanout: &mut fanout,
            },
            _ => FeatureGeometry::AreaLabel { point: &point },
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
    let mut records = Vec::new();
    let mut scratch = PointEmitScratch::new();
    emit_point_or_centroid(7, &coords, None, &m, 0, 1, &mut records, &mut scratch);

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
        line_is_closed(&coords),
        false,
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
        &mut AttrCache::for_match(&m.attrs),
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
        line_is_closed(&coords),
        false,
        &m,
        0,
        0,
        &mut records,
        &mut scratch,
        &mut AttrCache::for_match(&m.attrs),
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
fn short_streets_line_survives_at_z14() {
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
        line_is_closed(&coords),
        false,
        &m,
        0,
        14,
        &mut records,
        &mut scratch,
        &mut AttrCache::for_match(&m.attrs),
    );

    // The top zoom emits the quantized source.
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
    let origin = (1 << 25) + 672;
    let from_base = |x, y| {
        let scale = f64::from(1 << 26);
        Point::new(f64::from(origin + x) / scale, f64::from(origin + y) / scale)
    };
    let coords = [from_base(0, 0), from_base(320, 48), from_base(640, 0)];
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let vertices_at = |z: u8| {
        let mut records = Vec::new();
        let mut scratch = LineEmitScratch::new();
        emit_line_feature(
            1,
            &coords,
            &[false; 3],
            false,
            line_is_closed(&coords),
            false,
            &m,
            z,
            z,
            &mut records,
            &mut scratch,
            &mut AttrCache::for_match(&m.attrs),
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
        line_is_closed(&coords),
        false,
        &m,
        12,
        14,
        &mut full,
        &mut scratch,
        &mut AttrCache::for_match(&m.attrs),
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
        false,
        false,
        &m,
        0,
        0,
        &mut records_pinned,
        &mut scratch_pinned,
        &mut AttrCache::for_match(&m.attrs),
    );
    assert_eq!(records_pinned.len(), 1);

    let mut records_plain = Vec::new();
    let mut scratch_plain = LineEmitScratch::new();
    emit_line_feature(
        1099,
        &coords,
        &[false; 5],
        false,
        line_is_closed(&coords),
        false,
        &m,
        0,
        0,
        &mut records_plain,
        &mut scratch_plain,
        &mut AttrCache::for_match(&m.attrs),
    );
    assert_eq!(records_plain.len(), 1);

    let expected = localize_point(
        OSM_GRID
            .quantize_point(Point { x: 0.5, y: 0.10002 })
            .expect("in world"),
        0,
        0,
        0,
    );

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
    let expected = localize_point(OSM_GRID.quantize_point(start).expect("in world"), 0, 0, 0);
    for required in [false, true] {
        let mut records = Vec::new();
        let mut scratch = LineEmitScratch::new();
        emit_line_feature(
            1,
            &coords,
            &[false; 6],
            required,
            line_is_closed(&coords),
            false,
            &m,
            0,
            0,
            &mut records,
            &mut scratch,
            &mut AttrCache::for_match(&m.attrs),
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
        &mut AttrCache::for_match(&m.attrs),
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
        &mut AttrCache::for_match(&m.attrs),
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
#[allow(clippy::too_many_lines)]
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
            Attr::for_test("way_area", AttrValue::Float(15.0), 10),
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
        &mut AttrCache::for_match(&m_z0.attrs),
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
            Attr::for_test("way_area", AttrValue::Float(15.0), 10),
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
        &mut AttrCache::for_match(&m_z14.attrs),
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
        "way_area"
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
        &mut AttrCache::for_match(&m.attrs),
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
        &mut AttrCache::for_match(&m.attrs),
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
        &mut AttrCache::for_match(&m.attrs),
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(records_plain.len(), 1);
    assert_eq!(records_pinned.len(), 1);
    let (tile_id, _) = decode_key(&records_pinned[0]);
    let (z, tx, ty) = zxy(tile_id);
    let expected = localize_point(
        OSM_GRID.quantize_point(target).expect("in world"),
        z,
        tx,
        ty,
    );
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
fn emit_multipolygon_base_pins_keep_required_vertices() {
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
    let component = normalized_fixture(&outer);
    let mut keys = BasePins::default();
    keys.insert(OSM_GRID.quantize_point(target).expect("valid base point"));

    let mut records_plain = Vec::new();
    let mut records_pinned = Vec::new();
    let mut emit_plain = MultipolygonEmitScratch::new();
    let mut emit_pinned = MultipolygonEmitScratch::new();

    emit_multipolygon_feature(
        990,
        &component,
        &BasePins::default(),
        &m,
        13,
        13,
        &mut records_plain,
        &mut emit_plain,
        &mut AttrCache::for_match(&m.attrs),
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_multipolygon_feature(
        990,
        &component,
        &keys,
        &m,
        13,
        13,
        &mut records_pinned,
        &mut emit_pinned,
        &mut AttrCache::for_match(&m.attrs),
        None,
        1.0,
    )
    .expect("emit geometry");

    assert_eq!(records_plain.len(), 1);
    assert_eq!(records_pinned.len(), 1);
    let (tile_id, _) = decode_key(&records_pinned[0]);
    let (z, tx, ty) = zxy(tile_id);
    let expected = localize_point(
        OSM_GRID.quantize_point(target).expect("in world"),
        z,
        tx,
        ty,
    );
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
    emit_mercator_fixture(
        9902,
        &outer_a,
        &hole_a,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_mercator_fixture(
        9903,
        &outer_b,
        &hole_b,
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
    emit_mercator_fixture(
        9904,
        &zero_area_outer,
        &large_hole,
        &m,
        0,
        0,
        &mut records,
        &mut emit_scratch,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_mercator_fixture(
        9905,
        &tiny_outer,
        &bigger_than_outer_hole,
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
        &mut AttrCache::for_match(&m.attrs),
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
        &mut AttrCache::for_match(&m.attrs),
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
        &mut AttrCache::for_match(&m.attrs),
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

    let count = emit_mercator_fixture(
        401,
        &[],
        &[],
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
    let count = emit_mercator_fixture(
        402,
        &outer,
        &inners,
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
    let count = emit_mercator_fixture(
        403,
        &outer,
        &inners,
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
    emit_mercator_fixture(
        404,
        &outer,
        &[],
        &m,
        0,
        0,
        &mut outer_only,
        &mut emit_a,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_mercator_fixture(
        404,
        &outer,
        &inners,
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
    emit_mercator_fixture(
        405,
        &outer,
        &bowtie_inner,
        &m,
        13,
        13,
        &mut z13_records,
        &mut emit_13,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_mercator_fixture(
        405,
        &outer,
        &bowtie_inner,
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

    emit_mercator_fixture(
        4051,
        &bowtie_outer,
        &[],
        &m,
        13,
        13,
        &mut z13_records,
        &mut emit_13,
        None,
        1.0,
    )
    .expect("emit geometry");
    emit_mercator_fixture(
        4051,
        &bowtie_outer,
        &[],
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
    let count = emit_mercator_fixture(
        406,
        &outer,
        &[],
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
            line_is_closed(&line),
            false,
            &line_match,
            lo,
            hi,
            &mut records,
            &mut scratch,
            &mut AttrCache::for_match(&line_match.attrs),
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
            &mut AttrCache::for_match(&polygon_match.attrs),
            None,
            1.0,
        )
        .expect("emit geometry");
        records
    };
    let emit_multipolygon = |lo, hi| {
        let mut records = Vec::new();
        let mut scratch = MultipolygonEmitScratch::new();
        emit_mercator_fixture(
            3,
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
        fanout_caps: &[None; Layer::count()],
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
    let count = emit_line_feature(
        7,
        coords,
        &[],
        false,
        line_is_closed(coords),
        false,
        &m,
        1,
        1,
        &mut records,
        &mut scratch,
        &mut AttrCache::for_match(&m.attrs),
    );
    assert_eq!(
        usize::try_from(count).expect("record count fits usize"),
        records.len()
    );
    assert_eq!(records.len(), expected.len());
    for (record, &(x, tile_coords)) in records.iter().zip(expected) {
        assert_eq!(record.key.tile(), TileId::at(1, x, 0));
        let mut layer = mvt::FixtureLayer::new("streets");
        crate::wire_format::add_feature_to_layer(&mut layer, &record.data)
            .expect("emitted record decodes");
        let feature = &layer.features()[0];
        assert_eq!(feature.id, Some(7));
        assert_eq!(feature.geom_type, mvt::GeomType::LineString);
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
    let components = [Component {
        polygon: normalized_fixture(&outer),
        pins: BasePins::default(),
    }];
    let mut polygon = MultipolygonEmitScratch::new();
    let mut point = PointEmitScratch::new();
    let mut fanout = FanoutStats::new();
    let mut records = Vec::new();
    let ctx = EmitCtx {
        window: ZoomRange::new(12, 12).expect("z12 window"),
        fanout_caps: &[None; Layer::count()],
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
                    components: &components,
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

#[allow(clippy::too_many_arguments)]
fn emit_mercator_fixture(
    id: u64,
    outer: &[Point],
    holes: &[Vec<Point>],
    m: &LayerMatch,
    lo: u8,
    hi: u8,
    records: &mut impl FeatureRecordSink,
    scratch: &mut MultipolygonEmitScratch,
    cap: Option<u8>,
    tolerance: f64,
) -> Result<u64, RingCapError> {
    use crate::geometry::poly::{IntEmitScratch, boolean};
    let Ok(Some(draft)) = OSM_GRID.quantize_into(outer, holes, &mut ContourPool::default()) else {
        return Ok(0);
    };
    let mut shapes = Vec::new();
    boolean::normalize_into(&mut IntEmitScratch::new(), draft, Area::ZERO, &mut shapes);
    let mut total = 0;
    for shape in shapes {
        total += emit_multipolygon_feature(
            id,
            &shape,
            &BasePins::default(),
            m,
            lo,
            hi,
            records,
            scratch,
            &mut AttrCache::for_match(&m.attrs),
            cap,
            tolerance,
        )?;
    }
    Ok(total)
}

fn normalized_fixture(outer: &[Point]) -> BasePolygon {
    use crate::geometry::poly::{IntEmitScratch, boolean};
    let draft = OSM_GRID
        .quantize_into(outer, &[], &mut ContourPool::default())
        .expect("representable fixture")
        .expect("nonempty fixture");
    let mut shapes = Vec::new();
    boolean::normalize_into(&mut IntEmitScratch::new(), draft, Area::ZERO, &mut shapes);
    assert_eq!(shapes.len(), 1);
    shapes.pop().expect("normalized fixture")
}

#[test]
fn relation_world_copies_translate_pins_exactly() {
    let polygon = normalized_fixture(&square(0.999_99, 1.000_01));
    assert_eq!(
        relation_world_shifts(&polygon).collect::<Vec<_>>(),
        [-WORLD_BASE, 0]
    );
    let mut pins = BasePins::default();
    pins.insert(polygon.outer()[0]);
    let copy = polygon.translated_x(-WORLD_BASE).expect("valid copy");
    let mut moved = BasePins::default();
    moved
        .extend_translated(&pins, -WORLD_BASE)
        .expect("valid pins");
    assert!(moved.contains(copy.outer()[0]));
    assert!(!moved.contains(polygon.outer()[0]));
    let components = [Component { polygon, pins }];

    // The dispatch itself must emit the seam copy: the component's right
    // half lands in the last column, its wrapped left half in column 0.
    let m = test_layer_match(Layer::WaterPolygons, GeomExpect::Polygon);
    let caps = [None; Layer::count()];
    let ctx = EmitCtx {
        window: ZoomRange::new(14, 14).expect("z14 window"),
        fanout_caps: &caps,
        polygon_simplify_factor: 1.0,
    };
    let mut scratch = MultipolygonEmitScratch::new();
    let mut point = PointEmitScratch::new();
    let mut fanout = FanoutStats::new();
    let mut records = Vec::new();
    let count = emit_match(
        7,
        FeatureGeometry::Area {
            components: &components,
            polygon: &mut scratch,
            fanout: &mut fanout,
        },
        &m,
        &ctx,
        &mut records,
        &mut point,
    )
    .expect("seam component emits");
    assert_eq!(
        usize::try_from(count).expect("record count fits usize"),
        records.len()
    );
    let last = (1 << 14) - 1;
    let tiles: Vec<_> = records.iter().map(|r| r.key.tile()).collect();
    assert!(tiles.contains(&TileId::at(14, last, last)), "{tiles:?}");
    assert!(tiles.contains(&TileId::at(14, 0, last)), "{tiles:?}");
}

#[test]
fn relation_world_copy_simplifier_sees_translated_pins() {
    let m = test_layer_match(Layer::WaterPolygons, GeomExpect::Polygon);
    let caps = [None; Layer::count()];

    // The translated pin must reach the copy's simplifier: a near-collinear
    // vertex past the seam survives in the wrapped copy only when pinned.
    // Were the pins handed over untranslated, they would miss every copy
    // vertex and the column-0 output would match the unpinned run.
    // The bump is kept well under the z13 tolerance: the seam clip adds a
    // vertex west of the chain, and the chord from it must still leave the
    // target droppable when unpinned.
    let dx = 0.499_98;
    let target = pt(0.500_050_0 + dx, 0.500_010_05);
    let outer: Vec<Point> = [
        (0.500_010_0, 0.500_010_0),
        (0.500_030_0, 0.500_010_02),
        (target.x - dx, target.y),
        (0.500_070_0, 0.500_010_02),
        (0.500_090_0, 0.500_010_0),
        (0.500_090_0, 0.500_090_0),
        (0.500_010_0, 0.500_090_0),
        (0.500_010_0, 0.500_010_0),
    ]
    .iter()
    .map(|&(x, y)| pt(x + dx, y))
    .collect();
    let component = normalized_fixture(&outer);
    assert_eq!(
        relation_world_shifts(&component).collect::<Vec<_>>(),
        [-WORLD_BASE, 0]
    );
    let mut target_pins = BasePins::default();
    target_pins.insert(OSM_GRID.quantize_point(target).expect("valid base point"));
    let ctx13 = EmitCtx {
        window: ZoomRange::new(13, 13).expect("z13 window"),
        fanout_caps: &caps,
        polygon_simplify_factor: 1.0,
    };
    let wrapped_points = |pins: BasePins| {
        let components = [Component {
            polygon: component.clone(),
            pins,
        }];
        let mut scratch = MultipolygonEmitScratch::new();
        let mut point = PointEmitScratch::new();
        let mut fanout = FanoutStats::new();
        let mut records = Vec::new();
        emit_match(
            7,
            FeatureGeometry::Area {
                components: &components,
                polygon: &mut scratch,
                fanout: &mut fanout,
            },
            &m,
            &ctx13,
            &mut records,
            &mut point,
        )
        .expect("seam component emits");
        let wrapped: Vec<_> = records
            .iter()
            .filter(|r| zxy(decode_key(r).0).1 == 0)
            .collect();
        assert_eq!(wrapped.len(), 1, "one wrapped record in column 0");
        let (z, tx, ty) = zxy(decode_key(wrapped[0]).0);
        let shifted = OSM_GRID
            .quantize_point(pt(target.x - 1.0, target.y))
            .expect("shifted point in world");
        let layer = decode_to_layer(&wrapped[0].data);
        (
            decode_commands_to_abs_coords(&layer.features()[0].geometry),
            localize_point(shifted, z, tx, ty),
        )
    };
    let (pinned_pts, expected) = wrapped_points(target_pins);
    let (plain_pts, _) = wrapped_points(BasePins::default());
    assert!(
        contains_point_near(&pinned_pts, expected),
        "expected {expected:?}, pinned={pinned_pts:?}, plain={plain_pts:?}",
    );
    assert!(
        !contains_point_near(&plain_pts, expected),
        "expected {expected:?}, pinned={pinned_pts:?}, plain={plain_pts:?}",
    );
}

#[test]
fn fanout_count_includes_buffer_neighbours() {
    // The bbox fits entirely inside one tile, but all four buffered
    // cells at this corner can receive its polygon.
    let rect = Rect::new(Grid::<2>::new().space(), 4100, 4100, 4200, 4200);
    assert_eq!(Grid::<2>::new().cover(rect, 2, TILE_BUFFER_I32).count(), 4);
    let rect_base = Rect::new(
        OSM_GRID.space(),
        rect.min_x() << 12,
        rect.min_y() << 12,
        rect.max_x() << 12,
        rect.max_y() << 12,
    );
    assert_eq!(OSM_GRID.cover(rect_base, 2, TILE_BUFFER_I32).count(), 4);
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

fn brute_force_zoom_set(bbox: Rect<Base<MAX_ZOOM>>, z_lo: u8, z_hi: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for z in (z_lo..=z_hi).rev() {
        if subpixel_at(bbox, z) {
            break;
        }
        out.push(z);
    }
    out.sort_unstable();
    out
}

fn planned_zoom_set(bbox: Rect<Base<MAX_ZOOM>>, z_lo: u8, z_hi: u8) -> Vec<u8> {
    polygon_z_start_base(bbox, z_lo, z_hi).map_or_else(Vec::new, |start| (start..=z_hi).collect())
}

#[test]
fn zoom_set_parity_bruteforce() {
    let bbox = |lo, hi| {
        let a = OSM_GRID.quantize_point(pt(lo, lo)).expect("in world");
        let b = OSM_GRID.quantize_point(pt(hi, hi)).expect("in world");
        Rect::new(OSM_GRID.space(), a.x, a.y, b.x, b.y)
    };
    let wide = bbox(0.25, 0.75);
    let tiny = bbox(0.5, 0.500_000_001);
    for (bounds, top) in [(wide, 14), (tiny, 14), (tiny, 13)] {
        assert_eq!(
            planned_zoom_set(bounds, 0, top),
            brute_force_zoom_set(bounds, 0, top)
        );
    }
    assert_eq!(planned_zoom_set(tiny, 0, 14), vec![14]);
    assert!(planned_zoom_set(tiny, 0, 13).is_empty());
}

fn base_rect(min: (f64, f64), max: (f64, f64)) -> Rect<Base<MAX_ZOOM>> {
    let a = OSM_GRID.quantize_point(pt(min.0, min.1)).expect("in world");
    let b = OSM_GRID.quantize_point(pt(max.0, max.1)).expect("in world");
    Rect::new(OSM_GRID.space(), a.x, a.y, b.x, b.y)
}

fn capped(fanout: &FanoutStats, z: u8) -> (u64, u64) {
    fanout.capped_at(LayerZoom::new(Layer::Buildings, z).expect("profile zoom"))
}

#[test]
fn cap_suffix_property() {
    let shape = CapShape {
        bbox: base_rect((0.1, 0.1), (0.9, 0.9)),
        z_start: 0,
    };
    let mut fanout = FanoutStats::new();
    let cap = NonZeroU32::new(4).expect("nonzero");
    let floor = match_cap_floor(&[shape], 0, 4, Layer::Buildings, 777, cap, &mut fanout);
    assert_eq!(floor, 1);
    assert_eq!(capped(&fanout, 1), (0, 0));
    let tiles: Vec<u64> = (2..=4)
        .map(|z| {
            let (features, tiles) = capped(&fanout, z);
            assert_eq!(features, 1);
            tiles
        })
        .collect();
    assert!(tiles.windows(2).all(|w| w[0] <= w[1]), "{tiles:?}");
}

#[test]
fn cap_counts_a_seam_match_once_over_both_copies() {
    // Each copy alone covers one z1 tile; together they cover two edge
    // columns, so the match as a whole exceeds cap 1 at z1.
    let east = CapShape {
        bbox: base_rect((0.999_0, 0.3), (0.999_9, 0.31)),
        z_start: 0,
    };
    let west = CapShape {
        bbox: base_rect((0.000_1, 0.3), (0.001_0, 0.31)),
        z_start: 0,
    };
    let cap = NonZeroU32::new(1).expect("nonzero");
    let mut fanout = FanoutStats::new();
    assert_eq!(
        match_cap_floor(&[east], 0, 3, Layer::Buildings, 7, cap, &mut fanout),
        3
    );
    assert_eq!(
        match_cap_floor(&[east, west], 0, 3, Layer::Buildings, 7, cap, &mut fanout),
        0
    );
    // One event per suppressed zoom for the match, not one per copy.
    assert_eq!(capped(&fanout, 1), (1, 2));
    assert_eq!(capped(&fanout, 3).0, 1);
}

#[test]
fn cell_range_union_counts_each_cell_once() {
    let grid = Grid::<2>::new();
    let range = |lo, hi| grid.cover(Rect::new(grid.space(), lo, lo, hi, hi), 2, 0);
    let a = range(100, 5000);
    let b = range(5000, 9000);
    let far = range(13000, 13100);
    assert_eq!((a.count(), b.count()), (4, 4));
    assert_eq!(CellRange::union_count(&[a, b]), 7);
    assert_eq!(CellRange::union_count(&[a, b, far, a]), 8);
    assert_eq!(CellRange::<2>::union_count(&[]), 0);
}

#[test]
fn cap_counts_overlapping_components_once_per_tile() {
    // Two components covering the same four z1 tiles: the sum is eight,
    // the union four, and cap 4 admits z1; z2 covers sixteen.
    let shape = CapShape {
        bbox: base_rect((0.2, 0.2), (0.8, 0.8)),
        z_start: 0,
    };
    let cap = NonZeroU32::new(4).expect("nonzero");
    let mut fanout = FanoutStats::new();
    let floor = match_cap_floor(&[shape, shape], 0, 2, Layer::Buildings, 7, cap, &mut fanout);
    assert_eq!(floor, 1);
    assert_eq!(capped(&fanout, 1), (0, 0));
    assert_eq!(capped(&fanout, 2).0, 1);
}

#[test]
fn cap_ignores_shapes_before_their_root_and_records_window_zooms_only() {
    // The quadrant shape covers 1, 4 and 16 tiles at z1..z3. The small
    // component lies in a tile of its own and roots at z3: counted from
    // z2 it would make five and trip cap 4 there, but it waits for its
    // root, so the overflow is z3.
    let quadrant = CapShape {
        bbox: base_rect((0.1, 0.1), (0.4, 0.4)),
        z_start: 0,
    };
    let small = CapShape {
        bbox: base_rect((0.7, 0.7), (0.700_1, 0.700_1)),
        z_start: 3,
    };
    let cap = NonZeroU32::new(4).expect("nonzero");
    let mut fanout = FanoutStats::new();
    let floor = match_cap_floor(
        &[quadrant, small],
        0,
        4,
        Layer::Buildings,
        7,
        cap,
        &mut fanout,
    );
    assert_eq!(floor, 2);
    assert_eq!(capped(&fanout, 2), (0, 0));
    assert_eq!(capped(&fanout, 3), (1, 17));
    // A floor above the small component's root refuses it entirely.
    let m = test_layer_match(Layer::Buildings, GeomExpect::Polygon);
    assert_eq!(polygon_zoom_plan(small.bbox, &m, 0, 4, Some(floor)), None);

    // An overflow below the window keeps its floor, and only window zooms
    // are recorded.
    let wide = CapShape {
        bbox: base_rect((0.1, 0.1), (0.9, 0.9)),
        z_start: 0,
    };
    let mut fanout = FanoutStats::new();
    let floor = match_cap_floor(&[wide], 3, 4, Layer::Buildings, 7, cap, &mut fanout);
    assert_eq!(floor, 1);
    assert_eq!(capped(&fanout, 2), (0, 0));
    assert_eq!(capped(&fanout, 3).0, 1);
    assert_eq!(polygon_zoom_plan(wide.bbox, &m, 3, 4, Some(floor)), None);
}

#[test]
fn cap_cutoff_holds_when_a_deeper_count_fits_again() {
    // A thin shape 96 zoom-space units from a z1 tile boundary reaches the
    // neighbour's 128-unit buffer at z1 but not at z2, where the gap is 192.
    let tile = 1_i64 << (OSM_GRID.shift(1) + 12);
    let unit = 1_i64 << OSM_GRID.shift(1);
    let x0 = i32::try_from(tile - 96 * unit - 1000 * unit).expect("fits");
    let x1 = i32::try_from(tile - 96 * unit).expect("fits");
    let y0 = i32::try_from(tile / 2 + 100 * unit).expect("fits");
    let y1 = i32::try_from(tile - 300 * unit).expect("fits");
    let bbox = Rect::new(OSM_GRID.space(), x0, y0, x1, y1);
    assert_eq!(OSM_GRID.cover(bbox, 1, TILE_BUFFER_I32).count(), 2);
    assert_eq!(OSM_GRID.cover(bbox, 2, TILE_BUFFER_I32).count(), 1);
    let cap = NonZeroU32::new(1).expect("nonzero");
    let mut fanout = FanoutStats::new();
    let shape = CapShape { bbox, z_start: 0 };
    assert_eq!(
        match_cap_floor(&[shape], 0, 3, Layer::Buildings, 7, cap, &mut fanout),
        0
    );
    assert_eq!(capped(&fanout, 2), (1, 1));
}

/// The per-match cache returns, at every zoom, the bytes the per-zoom
/// encoder writes, whatever order its intervals are first asked for in.
#[test]
fn attr_cache_matches_per_zoom_encoding() {
    let attrs = [
        Attr::for_test("kind", AttrValue::Str(Cow::Borrowed("water")), 0),
        Attr::for_test("surface", AttrValue::Str(Cow::Borrowed("paved")), 14),
        Attr::for_test("bridge", AttrValue::Bool(true), 11),
        Attr::for_test("name", AttrValue::Str(Cow::Borrowed("Vej")), 0),
        Attr::for_test("tunnel", AttrValue::Bool(false), 11),
    ];
    let mut cache = AttrCache::for_match(&attrs);
    let mut want = Vec::new();
    for z in [14, 3, 11, 0, 12, 14, 10, 13] {
        crate::wire_format::encode_attrs_bytes(&mut want, &attrs, z);
        assert_eq!(cache.for_zoom(&attrs, z), want.as_slice(), "z{z}");
    }
    let mut none = AttrCache::for_match(&[]);
    assert_eq!(none.for_zoom(&[], 7), [0]);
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
            Attr::for_test("way_area", AttrValue::Float(12.0), 13),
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
        &mut AttrCache::for_match(&m.attrs),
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

        let mut lb = mvt::FixtureLayer::new("test");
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
            assert!(keys.contains(&"way_area"));
        } else {
            assert!(!keys.contains(&"way_area"));
        }
    }
}

#[test]
fn quantize_collapse_to_one_point_emits_nothing() {
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let offset = 1.0 / f64::from(1 << 29);
    let make_point = |step| Point::new(0.5 + step * offset, 0.5);
    for coords in [
        [
            make_point(0.0),
            make_point(1.0),
            make_point(2.0),
            make_point(3.0),
        ],
        [
            make_point(0.0),
            make_point(1.0),
            make_point(2.0),
            make_point(0.0),
        ],
    ] {
        let mut records = Vec::new();
        assert_eq!(
            emit_line_feature(
                1,
                &coords,
                &[],
                false,
                line_is_closed(&coords),
                false,
                &m,
                0,
                MAX_ZOOM,
                &mut records,
                &mut LineEmitScratch::new(),
                &mut AttrCache::for_match(&m.attrs)
            ),
            0
        );
        assert!(records.is_empty());
    }
}

#[test]
fn closed_streets_loop_deduping_to_two_points_is_an_out_and_back() {
    let m = test_layer_match(Layer::Streets, GeomExpect::Line);
    let unit = 1.0 / f64::from(1 << 26);
    let a = Point::new(0.25 + 8160.0 * unit, 0.25 + 1024.0 * unit);
    let b = Point::new(0.25 + 8224.0 * unit, a.y);
    let near_b = Point::new(b.x, b.y + 1.0 / f64::from(1 << 29));
    let coords = [a, b, near_b, a];
    for z in [0, 13, MAX_ZOOM] {
        let mut records = Vec::new();
        assert!(
            emit_line_feature(
                1,
                &coords,
                &[],
                false,
                line_is_closed(&coords),
                false,
                &m,
                z,
                z,
                &mut records,
                &mut LineEmitScratch::new(),
                &mut AttrCache::for_match(&m.attrs)
            ) > 0
        );
        let mut complete = 0;
        for record in records {
            let (_, tx, ty) = zxy(record.key.tile());
            // Only inspect tiles containing both authored chord endpoints.
            let localize =
                |p| localize_point(OSM_GRID.quantize_point(p).expect("in world"), z, tx, ty);
            let (a, b) = (localize(a), localize(b));
            let layer = decode_to_layer(&record.data);
            let vertices = decode_commands_to_abs_coords(&layer.features()[0].geometry);
            if [a, b]
                .iter()
                .all(|&(x, y)| (-128..=4224).contains(&x) && (-128..=4224).contains(&y))
            {
                assert_eq!(vertices, [a, b, a]);
                complete += 1;
            }
        }
        assert!(complete > 0);
    }
}

use crate::geometry::polygon::{Area, MIN_POLY_AREA_AREA};

fn polygon_min_area(z: u8, layer: Layer) -> Area {
    if z >= MAX_ZOOM || layer == Layer::StreetPolygons || layer == Layer::Bridges {
        Area::ZERO
    } else {
        MIN_POLY_AREA_AREA
    }
}

const OSM_DP_TOL_PX: i64 = RENDER_PX.get();

fn polygon_dp_tol(z: u8, tol_scale: f64) -> ExtentUnits {
    if z >= MAX_ZOOM {
        ExtentUnits::new(0)
    } else {
        #[allow(clippy::cast_possible_truncation)]
        let tol = (OSM_DP_TOL_PX as f64 * tol_scale).round() as i64;
        ExtentUnits::new(tol.max(0))
    }
}

#[test]
fn osm_policy_matches_legacy_closures() {
    for z in 0..=MAX_ZOOM {
        for layer in Layer::ALL {
            for tol_scale in [0.1, 0.5, 1.0, 2.5, 10.0] {
                let policy = OsmPolygonPolicy {
                    min_area: layer.polygon_min_area(),
                    tol_scale,
                };
                let tol = polygon_dp_tol(z, tol_scale);
                assert_eq!(
                    policy.at(z),
                    ZoomPolicy {
                        simplify: if tol.get() == 0 {
                            Simplify::None
                        } else {
                            Simplify::Dp { tol }
                        },
                        min_area: polygon_min_area(z, layer),
                        thin_window: tol > WINDOW_DP_TOL,
                        convex_fast_path: tol.get() > 0,
                    }
                );
            }
        }
    }
}
