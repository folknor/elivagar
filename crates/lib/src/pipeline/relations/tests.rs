use super::*;
use crate::geometry::projection::Point;
use crate::mvt;
use crate::shortbread::{AttrValue, Layer, LayerMatch};
use crate::test_support::{decode_to_layer, merc_as_e7};

/// The finished boundary_labels match of a closed administrative way with
/// the given admin level and area.
fn finished_boundary_label(admin_level: &str, area_m2: f64) -> LayerMatch<'static> {
    let pairs = [
        ("boundary", "administrative"),
        ("admin_level", admin_level),
        ("name", "TestCountry"),
    ];
    shortbread::match_element(
        &shortbread::Tags::new(&pairs),
        shortbread::OsmGeomType::ClosedWay,
        None,
        shortbread::Profile::Shortbread1_0,
    )
    .into_owned()
    .finish(|| area_m2)
    .into_iter()
    .find(|m| m.layer == Layer::BoundaryLabels)
    .expect("boundary label match")
}

/// admin_level=2 with area >= 2,000,000 km^2 -> min_zoom overridden to 2
#[test]
fn country_label_starts_at_z2_at_the_two_million_km2_threshold() {
    let area_m2 = 2_000_000.0 * 1e6; // exactly 2M km^2
    let label = finished_boundary_label("2", area_m2);

    assert_eq!(label.min_zoom, 2);
    // Also verify way_area was added (in hectares), last
    let way_area_attr = label.attrs.last().expect("attrs");
    assert_eq!(way_area_attr.key(), shortbread::AttrKey::WayArea);
    if let AttrValue::Float(h) = *way_area_attr.value() {
        let expected_hectares = area_m2 / 10_000.0;
        assert!(
            (h - expected_hectares).abs() < 0.01,
            "way_area hectares mismatch"
        );
    } else {
        panic!("way_area should be Float");
    }
}

/// admin_level=4 with area >= 700,000 km^2 -> min_zoom overridden to 3
#[test]
fn state_label_starts_at_z3_at_the_700k_km2_threshold() {
    let area_m2 = 700_000.0 * 1e6;
    assert_eq!(finished_boundary_label("4", area_m2).min_zoom, 3);
}

/// admin_level=4 with area >= 100,000 km^2 (but < 700,000) -> min_zoom overridden to 4
#[test]
fn state_label_starts_at_z4_between_the_two_area_thresholds() {
    let area_m2 = 150_000.0 * 1e6; // 150k km^2
    assert_eq!(finished_boundary_label("4", area_m2).min_zoom, 4);
}

/// admin_level=4 with area < 100,000 km^2 -> min_zoom stays at default (5)
#[test]
fn state_label_keeps_z5_below_the_minimum_area_threshold() {
    let area_m2 = 50_000.0 * 1e6; // 50k km^2 - below 100k threshold
    assert_eq!(
        finished_boundary_label("4", area_m2).min_zoom,
        5,
        "small area should keep default min_zoom=5"
    );
}

/// Finishing measures the area only when a match has an area rule, and once
/// however many do; other layers are unchanged by it.
#[test]
fn finishing_measures_area_only_for_area_rules() {
    let building = [("building", "yes")];
    let matches = shortbread::match_element(
        &shortbread::Tags::new(&building),
        shortbread::OsmGeomType::ClosedWay,
        None,
        shortbread::Profile::Shortbread1_0,
    )
    .finish(|| panic!("a building has no area rule"));
    let building = matches
        .iter()
        .find(|m| m.layer == Layer::Buildings)
        .expect("building");
    assert_eq!(building.min_zoom, 14);
    assert_eq!(building.attrs.len(), 1, "only the constant dummy");

    let calls = std::cell::Cell::new(0);
    let label = [("boundary", "administrative"), ("admin_level", "2")];
    let _ = shortbread::match_element(
        &shortbread::Tags::new(&label),
        shortbread::OsmGeomType::ClosedWay,
        None,
        shortbread::Profile::Shortbread1_0,
    )
    .finish(|| {
        calls.set(calls.get() + 1);
        1.0
    });
    assert_eq!(calls.get(), 1);
}

#[test]
fn relation_labels_aggregate_components_once_per_layer_per_zoom() {
    let rectangle = |x0, y0, x1, y1| {
        vec![
            Point::new(x0, y0),
            Point::new(x1, y0),
            Point::new(x1, y1),
            Point::new(x0, y1),
            Point::new(x0, y0),
        ]
    };
    let outer = rectangle(0.125, 0.125, 0.375, 0.375);
    let hole = rectangle(0.1875, 0.1875, 0.3125, 0.3125);
    let smaller = rectangle(0.4375, 0.1875, 0.5625, 0.3125);
    let layers = [
        Layer::WaterPolygonsLabels,
        Layer::BoundaryLabels,
        Layer::Addresses,
        Layer::StreetsPolygonsLabels,
        Layer::PublicTransport,
        Layer::Pois,
    ];
    let matches = layers
        .iter()
        .map(|&layer| LayerMatch {
            layer,
            min_zoom: 0,
            geom_expect: layer.polygon_point_geom_expect(),
            paint_rank: 0,
            attrs: SmallVec::new(),
        })
        .collect();
    let relation = PreparedRelation {
        osm_id: 42,
        matches,
        member_ways: vec![
            MemberWay {
                role: MemberRole::Outer,
                first_ref: 1,
                last_ref: 1,
                coords: outer.iter().map(merc_as_e7).collect(),
            },
            MemberWay {
                role: MemberRole::Inner,
                first_ref: 2,
                last_ref: 2,
                coords: hole.iter().map(merc_as_e7).collect(),
            },
            MemberWay {
                role: MemberRole::Outer,
                first_ref: 3,
                last_ref: 3,
                coords: smaller.iter().map(merc_as_e7).collect(),
            },
        ],
    };
    let mut sink = RecordSink::new();
    let mut point = PointEmitScratch::new();
    let mut polygon = MultipolygonEmitScratch::new();
    let mut fanout = FanoutStats::new();
    process_prepared_relation_into(
        relation,
        ZoomRange::new(4, 5).expect("valid zoom range"),
        &mut sink,
        &mut point,
        &mut polygon,
        &[None; Layer::count()],
        1.0,
        &mut fanout,
    )
    .expect("emit relation");
    assert_eq!(sink.records.len(), 12, "one point per layer per zoom");
    let mut counts = [[0; 2]; 6];
    for record in &sink.records {
        let (zoom, tx, ty) = record.key.tile().coord();
        let layer_index = layers
            .iter()
            .position(|layer| Some(*layer) == record.key.layer())
            .expect("expected label layer");
        counts[layer_index][usize::from(zoom - 4)] += 1;
        let decoded = decode_to_layer(record.bytes(&sink.payload));
        let feature = &decoded.features()[0];
        assert_eq!(feature.id, Some(423));
        let coords = crate::mvt::decode::decode_positions(&feature.geometry);
        assert_eq!(coords.len(), 1);
        let global_x = i32::try_from(tx).expect("z5 tile coordinate") * 4096 + coords[0].0;
        let global_y = i32::try_from(ty).expect("z5 tile coordinate") * 4096 + coords[0].1;
        if layers[layer_index] == Layer::WaterPolygonsLabels {
            // Net areas are 3/64 and 1/64, with centers x=1/4 and x=1/2.
            assert_eq!((global_x, global_y), (1280 << zoom, 1024 << zoom));
        } else {
            let scale = 4096.0 * f64::from(1u32 << zoom);
            let point = Point::new(f64::from(global_x) / scale, f64::from(global_y) / scale);
            assert!(geometry::polygon::point_in_polygon(&point, &outer));
            assert!(!geometry::polygon::point_in_polygon(&point, &hole));
        }
    }
    assert_eq!(counts, [[1, 1]; 6]);
}

#[test]
fn relation_boundary_area_subtracts_holes_before_selecting_label_zoom() {
    // Scale rectangle widths to exercise the actual geographic area calculation.
    // Gross area is 130,000 km2 (z4); net area is 90,000 km2 (z5).
    let rectangle = |x, area_m2, inner| {
        let (y0, y1) = if inner {
            (0.497, 0.503)
        } else {
            (0.495, 0.505)
        };
        let unit = [
            Point::new(0.0, y0),
            Point::new(1.0, y0),
            Point::new(1.0, y1),
            Point::new(0.0, y1),
        ];
        let width = area_m2 / geometry::polygon::area_sq_meters(&unit);
        vec![
            Point::new(x, y0),
            Point::new(x + width, y0),
            Point::new(x + width, y1),
            Point::new(x, y1),
            Point::new(x, y0),
        ]
    };
    for reverse in [false, true] {
        let member_ways = [
            (MemberRole::Outer, 0.49, 120e9),
            (MemberRole::Inner, 0.491, 40e9),
            (MemberRole::Outer, 0.52, 10e9),
        ]
        .into_iter()
        .map(|(role, x, area)| {
            let mut coords = rectangle(x, area, role == MemberRole::Inner);
            if reverse {
                coords.reverse();
            }
            MemberWay {
                role,
                first_ref: 0,
                last_ref: 0,
                coords: coords.iter().map(merc_as_e7).collect(),
            }
        })
        .collect();
        let tags = [
            ("type", "boundary"),
            ("boundary", "administrative"),
            ("admin_level", "2"),
        ];
        let relation = PreparedRelation {
            osm_id: 42,
            matches: shortbread::area_relation_matches(
                &shortbread::Tags::new(&tags),
                shortbread::Profile::Shortbread1_0,
            )
            .expect("boundary matches")
            .into_owned(),
            member_ways,
        };
        let mut sink = RecordSink::new();
        process_prepared_relation_into(
            relation,
            ZoomRange::new(4, 5).expect("valid zoom range"),
            &mut sink,
            &mut PointEmitScratch::new(),
            &mut MultipolygonEmitScratch::new(),
            &[None; Layer::count()],
            1.0,
            &mut FanoutStats::new(),
        )
        .expect("emit relation");
        let labels: Vec<_> = sink
            .records
            .iter()
            .filter(|r| r.key.layer() == Some(Layer::BoundaryLabels))
            .collect();
        assert_eq!(labels.len(), 1, "net area must defer the label to z5");
        assert_eq!(labels[0].key.tile().coord().0, 5);
        let layer = decode_to_layer(labels[0].bytes(&sink.payload));
        let feature = &layer.features()[0];
        let (_, value) = feature
            .tags
            .iter()
            .find(|(key, _)| {
                layer.keys()[usize::try_from(*key).expect("key index fits usize")].as_str()
                    == "way_area"
            })
            .expect("way_area");
        let mvt::Value::Double(hectares) =
            &layer.values()[usize::try_from(*value).expect("value index fits usize")]
        else {
            panic!("way_area should be a double");
        };
        assert!((hectares - 9e6).abs() < 500.0);
    }
}
