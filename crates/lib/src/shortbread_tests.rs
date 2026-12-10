//! Shortbread profile specification tests, loaded by `shortbread/mod.rs`.

use super::boundaries::{AdminLevel, BoundaryMeta};
use super::*;
use std::borrow::Cow;

/// A match as these tests read it: attributes lowered to what a consumer
/// sees, `(key name, value, from_zoom)`, with kinds as strings.
struct TestMatch {
    layer: Layer,
    min_zoom: u8,
    geom_expect: GeomExpect,
    paint_rank: u16,
    attrs: Vec<(&'static str, AttrValue<'static>, u8)>,
}

/// The profile's matches before any measurement (no relation metadata,
/// pending area rules dropped). Shadows the crate function for this module.
fn match_element(tags: &Tags<'_>, geom_type: OsmGeomType) -> Vec<TestMatch> {
    match_with_relation(tags, geom_type, None)
}

/// A way member of one `type=boundary` `admin_level=2` relation.
const COUNTRY_MEMBER: Option<BoundaryMeta> = Some(BoundaryMeta {
    min_admin_level: Some(AdminLevel::Country),
    disputed: false,
});

/// [`match_element`] with the metadata the way's parent boundary relations
/// folded onto it.
fn match_with_relation(
    tags: &Tags<'_>,
    geom_type: OsmGeomType,
    boundary: Option<BoundaryMeta>,
) -> Vec<TestMatch> {
    match_profiled(tags, geom_type, boundary, Profile::Shortbread1_0)
}

/// [`match_with_relation`] under a named profile.
fn match_profiled(
    tags: &Tags<'_>,
    geom_type: OsmGeomType,
    boundary: Option<BoundaryMeta>,
    profile: Profile,
) -> Vec<TestMatch> {
    super::match_element(tags, geom_type, boundary, profile)
        .into_owned()
        .into_provisional()
        .into_iter()
        .map(|m| TestMatch {
            layer: m.layer,
            min_zoom: m.min_zoom,
            geom_expect: m.geom_expect,
            paint_rank: m.paint_rank,
            attrs: m
                .attrs
                .iter()
                .map(|a| {
                    let value = match &a.value {
                        AttrValue::Kind(kind) => AttrValue::Str(Cow::Borrowed(kind.name())),
                        other => other.clone(),
                    };
                    (a.key.name(), value, a.from_zoom)
                })
                .collect(),
        })
        .collect()
}

#[test]
fn input_geometry_dispatch_uses_the_layer_acceptance_declarations() {
    let cases: [(OsmGeomType, &[Layer]); 4] = [
        (
            OsmGeomType::Node,
            &[
                Layer::PlaceLabels,
                Layer::Addresses,
                Layer::StreetLabelsPoints,
                Layer::PublicTransport,
                Layer::Pois,
            ],
        ),
        (
            OsmGeomType::OpenWay,
            &[
                Layer::WaterLines,
                Layer::WaterLinesLabels,
                Layer::DamLines,
                Layer::PierLines,
                Layer::Boundaries,
                Layer::Streets,
                Layer::StreetLabels,
                Layer::Aerialways,
                Layer::Ferries,
            ],
        ),
        (
            OsmGeomType::ClosedWay,
            &[
                Layer::WaterPolygons,
                Layer::WaterPolygonsLabels,
                Layer::WaterLines,
                Layer::WaterLinesLabels,
                Layer::DamLines,
                Layer::DamPolygons,
                Layer::PierLines,
                Layer::PierPolygons,
                Layer::Boundaries,
                Layer::BoundaryLabels,
                Layer::Land,
                Layer::Sites,
                Layer::Buildings,
                Layer::Addresses,
                Layer::Streets,
                Layer::StreetPolygons,
                Layer::StreetLabels,
                Layer::StreetsPolygonsLabels,
                Layer::Bridges,
                Layer::Aerialways,
                Layer::Ferries,
                Layer::PublicTransport,
                Layer::Pois,
            ],
        ),
        (
            OsmGeomType::MultiPolygon,
            &[
                Layer::WaterPolygons,
                Layer::WaterPolygonsLabels,
                Layer::DamPolygons,
                Layer::PierPolygons,
                Layer::BoundaryLabels,
                Layer::Land,
                Layer::Sites,
                Layer::Buildings,
                Layer::Addresses,
                Layer::StreetPolygons,
                Layer::StreetsPolygonsLabels,
                Layer::Bridges,
                Layer::PublicTransport,
                Layer::Pois,
            ],
        ),
    ];

    for (geom_type, expected_layers) in cases {
        let dispatched = layers_for_geometry(geom_type);
        assert_eq!(dispatched, expected_layers, "{geom_type:?}");
        for layer in Layer::ALL {
            assert_eq!(
                layer.accepts(geom_type),
                expected_layers.contains(&layer),
                "{layer:?} for {geom_type:?}",
            );
        }
    }
}

#[test]
fn polygon_point_strategies_follow_shortbread_fixture_geometry() {
    assert_eq!(
        Layer::WaterPolygonsLabels.polygon_point_strategy(),
        Some(PolygonPointStrategy::Centroid),
    );
    assert_eq!(
        Layer::Addresses.polygon_point_strategy(),
        Some(PolygonPointStrategy::CentroidIfConvex),
    );
    for layer in [
        Layer::BoundaryLabels,
        Layer::StreetsPolygonsLabels,
        Layer::PublicTransport,
        Layer::Pois,
    ] {
        assert_eq!(
            layer.polygon_point_strategy(),
            Some(PolygonPointStrategy::PointOnSurface),
            "{layer:?}",
        );
    }
    for layer in Layer::ALL {
        if ![
            Layer::WaterPolygonsLabels,
            Layer::Addresses,
            Layer::BoundaryLabels,
            Layer::StreetsPolygonsLabels,
            Layer::PublicTransport,
            Layer::Pois,
        ]
        .contains(&layer)
        {
            assert_eq!(layer.polygon_point_strategy(), None, "{layer:?}");
        }
    }
}

#[test]
fn test_highway_motorway_matches_streets_z5() {
    let tags = Tags::new(&[("highway", "motorway")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let street = matches
        .iter()
        .find(|m| m.layer == Layer::Streets)
        .expect("should match Streets");
    assert_eq!(street.min_zoom, 5);
    let kind = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind attr");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("motorway")));
}

#[test]
fn test_building_yes_matches_buildings_z14() {
    let tags = Tags::new(&[("building", "yes")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let bldg = matches
        .iter()
        .find(|m| m.layer == Layer::Buildings)
        .expect("should match Buildings");
    assert_eq!(bldg.min_zoom, 14);
    assert_eq!(bldg.attrs.len(), 1);
    assert_eq!(bldg.attrs[0].0, "dummy");
    assert_eq!(bldg.attrs[0].1, AttrValue::Int(1));
}

/// Shortbread 1.0 gives buildings only `dummy=1`; heights and levels are
/// not emitted, for ways and multipolygons alike.
#[test]
fn test_building_carries_only_dummy() {
    let tags = Tags::new(&[
        ("building", "yes"),
        ("height", "24.5"),
        ("min_height", "10 ft"),
        ("building:levels", "7"),
    ]);
    for geom in [OsmGeomType::ClosedWay, OsmGeomType::MultiPolygon] {
        let matches = match_element(&tags, geom);
        let bldg = matches
            .iter()
            .find(|m| m.layer == Layer::Buildings)
            .expect("should match Buildings");
        let keys: Vec<_> = bldg.attrs.iter().map(|(k, _, _)| *k).collect();
        assert_eq!(keys, ["dummy"], "{geom:?}");
        assert_eq!(bldg.attrs[0].1, AttrValue::Int(1), "{geom:?}");
        assert_eq!(bldg.geom_expect, GeomExpect::Polygon);
    }
    let tileset = crate::pipeline::shortbread_tileset(&[Layer::Buildings], Profile::Shortbread1_0);
    let fields: Vec<_> = tileset.vector_layers[0]
        .fields
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(fields, [("dummy", "Number")]);
}

#[test]
fn test_building_no_does_not_match() {
    let tags = Tags::new(&[("building", "no")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let bldg = matches.iter().find(|m| m.layer == Layer::Buildings);
    assert!(bldg.is_none(), "building=no should not match Buildings");
}

#[test]
fn test_osm_integer_parser_policy() {
    use crate::shortbread::osm_value::parse_int;
    assert_eq!(parse_int("1,5"), Some(15));
    assert_eq!(parse_int("1.5"), None);
}

#[test]
fn test_place_city_capital() {
    let tags = Tags::new(&[
        ("place", "city"),
        ("name", "Oslo"),
        ("capital", "yes"),
        ("population", "700000"),
    ]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let place = matches
        .iter()
        .find(|m| m.layer == Layer::PlaceLabels)
        .expect("should match PlaceLabels");
    let kind = place
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("capital")));
    assert_eq!(place.min_zoom, 4);
}

#[test]
fn test_natural_wood_becomes_forest() {
    let tags = Tags::new(&[("natural", "wood")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let land = matches
        .iter()
        .find(|m| m.layer == Layer::Land)
        .expect("should match Land");
    let kind = land
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("forest")));
    assert_eq!(land.min_zoom, 7);
}

#[test]
fn test_layer_names() {
    assert_eq!(Layer::WaterPolygons.name(), "water_polygons");
    assert_eq!(Layer::Streets.name(), "streets");
    assert_eq!(Layer::Pois.name(), "pois");
    assert_eq!(Layer::Boundaries.name(), "boundaries");
    assert_eq!(Layer::PlaceLabels.name(), "place_labels");
    assert_eq!(Layer::Buildings.name(), "buildings");
    assert_eq!(Layer::Ferries.name(), "ferries");
    assert_eq!(Layer::PublicTransport.name(), "public_transport");
    assert_eq!(Layer::StreetLabelsPoints.name(), "street_labels_points");
    assert_eq!(
        Layer::StreetsPolygonsLabels.name(),
        "streets_polygons_labels"
    );
}

#[test]
fn test_layer_count() {
    assert_eq!(Layer::count(), 26);
}

#[test]
fn all_layers_have_consistent_profile_and_vector_layer_descriptors() {
    use std::collections::BTreeSet;

    let tileset = crate::pipeline::shortbread_tileset(&Layer::ALL, Profile::Shortbread1_0);
    assert_eq!(PROFILE.len(), Layer::ALL.len());
    assert_eq!(tileset.vector_layers.len(), Layer::ALL.len());
    assert_eq!(MAX_ZOOM, 14);

    let mut names = BTreeSet::new();
    for (index, layer) in Layer::ALL.into_iter().enumerate() {
        let name = layer.name();
        let row = &PROFILE[index];
        let declaration = &tileset.vector_layers[index];
        assert!(!name.is_empty());
        assert!(names.insert(name), "duplicate layer name {name}");
        assert_eq!(Layer::from_name(name), Some(layer));
        assert_eq!(row.layer, layer, "profile row for {name}");
        assert_eq!(usize::from(layer.tile_order()), index, "{name} tile order",);
        assert!(
            crate::tiling::ZoomRange::new(layer.min_zoom(), MAX_ZOOM).is_some(),
            "{name} has an invalid zoom range",
        );
        assert_eq!(declaration.id, name);
        assert_eq!(declaration.min_zoom, layer.min_zoom(), "{name}");
        assert_eq!(
            declaration.fields,
            layer.fields(Profile::Shortbread1_0),
            "{name}"
        );
        assert_eq!(
            declaration.fields.len(),
            row.fields.len(),
            "{name} has duplicate field names",
        );
    }
}

#[test]
fn test_water_polygon_natural_water() {
    let tags = Tags::new(&[("natural", "water")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let water = matches
        .iter()
        .find(|m| m.layer == Layer::WaterPolygons)
        .expect("should match WaterPolygons");
    assert_eq!(water.min_zoom, 4);
    let kind = water
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("water")));
}

#[test]
fn test_boundary_admin_level_2() {
    let tags = Tags::new(&[
        ("boundary", "administrative"),
        ("admin_level", "2"),
        ("maritime", "yes"),
    ]);
    // The way's own admin tags draw nothing: lines come only from parent
    // boundary relations.
    assert!(
        !match_element(&tags, OsmGeomType::OpenWay)
            .iter()
            .any(|m| m.layer == Layer::Boundaries)
    );
    let matches = match_with_relation(&tags, OsmGeomType::OpenWay, COUNTRY_MEMBER);
    let boundary = matches
        .iter()
        .find(|m| m.layer == Layer::Boundaries)
        .expect("should match Boundaries");
    assert_eq!(boundary.min_zoom, 0);
    let maritime = boundary
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "maritime")
        .expect("should have maritime");
    assert_eq!(maritime.1, AttrValue::Bool(true));
}

#[test]
fn test_streets_tunnel_bridge() {
    let tags = Tags::new(&[
        ("highway", "primary"),
        ("tunnel", "yes"),
        ("bridge", "viaduct"),
    ]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let street = matches
        .iter()
        .find(|m| m.layer == Layer::Streets)
        .expect("should match Streets");
    let tunnel_attr = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "tunnel")
        .expect("should have tunnel");
    assert_eq!(tunnel_attr.1, AttrValue::Bool(true));
    let bridge_attr = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "bridge")
        .expect("should have bridge");
    assert_eq!(bridge_attr.1, AttrValue::Bool(true));
}

#[test]
fn test_street_link_stripped() {
    let tags = Tags::new(&[("highway", "motorway_link")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let street = matches
        .iter()
        .find(|m| m.layer == Layer::Streets)
        .expect("should match Streets");
    let kind = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("motorway")));
    let link = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "link")
        .expect("should have link");
    assert_eq!(link.1, AttrValue::Bool(true));
}

#[test]
fn test_ferry_with_motor_vehicle_no() {
    let tags = Tags::new(&[
        ("route", "ferry"),
        ("motor_vehicle", "no"),
        ("name", "Foot Ferry"),
    ]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let ferry = matches
        .iter()
        .find(|m| m.layer == Layer::Ferries)
        .expect("should match Ferries");
    assert_eq!(ferry.min_zoom, 12);
}

#[test]
fn test_ferry_default_zoom() {
    let tags = Tags::new(&[("route", "ferry"), ("name", "Car Ferry")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let ferry = matches
        .iter()
        .find(|m| m.layer == Layer::Ferries)
        .expect("should match Ferries");
    assert_eq!(ferry.min_zoom, 10);
}

#[test]
fn test_pois_restaurant_cuisine() {
    let tags = Tags::new(&[
        ("amenity", "restaurant"),
        ("name", "Pasta House"),
        ("cuisine", "italian"),
    ]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let poi = matches
        .iter()
        .find(|m| m.layer == Layer::Pois)
        .expect("should match Pois");
    let cuisine = poi
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "cuisine")
        .expect("should have cuisine");
    assert_eq!(cuisine.1, AttrValue::Str(Cow::Borrowed("italian")));
}

/// A value beyond Shortbread 1.0 is neither a POI nor an address
/// suppressor, on any geometry.
#[test]
fn test_pois_charging_station_is_an_address_not_a_poi() {
    let tags = Tags::new(&[
        ("amenity", "charging_station"),
        ("name", "Area Charger"),
        ("addr:housenumber", "7"),
    ]);
    for geom in [
        OsmGeomType::Node,
        OsmGeomType::ClosedWay,
        OsmGeomType::MultiPolygon,
    ] {
        let matches = match_element(&tags, geom);
        assert!(matches.iter().all(|m| m.layer != Layer::Pois), "{geom:?}");
        assert!(
            matches.iter().any(|m| m.layer == Layer::Addresses),
            "{geom:?}"
        );
    }
}

#[test]
fn test_pois_rich_tag_matrix_is_stable() {
    let tags = Tags::new(&[
        ("amenity", "cafe"),
        ("name", "FastCharge Downtown"),
        ("name:en", "FastCharge Downtown"),
        ("name:de", "SchnellLaden Zentrum"),
        ("addr:housenumber", "12B"),
        ("operator", "ChargeCo"),
        ("capacity", "8"),
        ("socket:type2", "yes"),
    ]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let poi = matches
        .iter()
        .find(|m| m.layer == Layer::Pois)
        .expect("cafe should match Pois");
    let amenity = poi
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "amenity")
        .expect("should have amenity");
    assert_eq!(amenity.1, AttrValue::Str(Cow::Borrowed("cafe")));
    assert!(
        poi.attrs.iter().any(|(k, _, _)| *k == "name"),
        "name should be preserved on POI output"
    );
    assert!(
        poi.attrs.iter().any(|(k, _, _)| *k == "name_en"),
        "name:en should be preserved on POI output"
    );
    assert!(
        poi.attrs.iter().any(|(k, _, _)| *k == "name_de"),
        "name:de should be preserved on POI output"
    );
    assert!(
        poi.attrs.iter().any(|(k, _, _)| *k == "housenumber"),
        "housenumber should be preserved on POI output"
    );
    assert!(
        matches.iter().all(|m| m.layer != Layer::Addresses),
        "a POI suppresses address output",
    );
}

#[test]
fn test_aerialway_cable_car() {
    let tags = Tags::new(&[("aerialway", "cable_car")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let aerial = matches
        .iter()
        .find(|m| m.layer == Layer::Aerialways)
        .expect("should match Aerialways");
    assert_eq!(aerial.min_zoom, 12);
    let kind = aerial
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("cable_car")));
}

#[test]
fn test_public_transport_aerodrome() {
    let tags = Tags::new(&[
        ("aeroway", "aerodrome"),
        ("name", "Oslo Airport"),
        ("iata", "OSL"),
    ]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let pt = matches
        .iter()
        .find(|m| m.layer == Layer::PublicTransport)
        .expect("should match PublicTransport");
    assert_eq!(pt.min_zoom, 11);
    let iata = pt
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "iata")
        .expect("should have iata");
    assert_eq!(iata.1, AttrValue::Str(Cow::Borrowed("OSL")));
}

#[test]
fn test_address_excluded_by_poi() {
    let tags = Tags::new(&[
        ("amenity", "restaurant"),
        ("addr:housenumber", "42"),
        ("name", "Bistro"),
    ]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let addr = matches.iter().find(|m| m.layer == Layer::Addresses);
    assert!(
        addr.is_none(),
        "POI elements should not appear in Addresses"
    );
    // But it should appear as a POI
    let poi = matches.iter().find(|m| m.layer == Layer::Pois);
    assert!(poi.is_some(), "should match Pois");
}

#[test]
fn test_address_housenumber() {
    let tags = Tags::new(&[("addr:housenumber", "12B")]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let addr = matches
        .iter()
        .find(|m| m.layer == Layer::Addresses)
        .expect("should match Addresses");
    assert_eq!(addr.min_zoom, 14);
    let hn = addr
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "housenumber")
        .expect("should have housenumber");
    assert_eq!(hn.1, AttrValue::Str(Cow::Borrowed("12B")));
}

#[test]
fn test_tags_helper() {
    let tags = Tags::new(&[("highway", "motorway"), ("name", "E6")]);
    assert_eq!(tags.get(k!("highway")), Some("motorway"));
    assert_eq!(tags.get(k!("surface")), None);
    assert!(tags.has(k!("name")));
    assert!(!tags.has(k!("ref")));
    assert!(tags.has_value(k!("highway"), "motorway"));
    assert!(!tags.has_value(k!("highway"), "trunk"));
    assert!(tags.has_any(k!("highway"), &["trunk", "motorway"]));
    assert!(!tags.has_any(k!("highway"), &["trunk", "primary"]));
}

/// The index keeps the linear scan's semantics: first occurrence for `get`
/// and `has`, any occurrence for `has_value` and `has_any`, present-empty
/// distinct from absent, keys outside the vocabulary ignored, and the same
/// answers for an element too long to index.
#[test]
fn indexed_tags_keep_first_and_any_occurrence_semantics() {
    let mut pairs = vec![
        ("source:geometry", "survey"),
        ("highway", "steps"),
        ("ref", ""),
        ("highway", "primary"),
        ("highway", "motorway"),
        ("nam", "x"),
        ("namee", "x"),
    ];
    let check = |tags: &Tags<'_>| {
        assert_eq!(tags.get(k!("highway")), Some("steps"));
        assert!(tags.has_value(k!("highway"), "motorway"));
        assert!(tags.has_any(k!("highway"), &["trunk", "primary"]));
        assert!(!tags.has_value(k!("highway"), "trunk"));
        assert_eq!(tags.get(k!("ref")), Some(""));
        assert!(tags.has(k!("ref")));
        assert!(!tags.has(k!("name")));
        assert!(!tags.has_value(k!("ref"), "x"));
    };
    check(&Tags::new(&pairs));
    pairs.extend(std::iter::repeat_n(("fixme", "x"), 300));
    check(&Tags::new(&pairs));
}

#[test]
fn test_state_capital() {
    let tags = Tags::new(&[("place", "city"), ("name", "Bergen"), ("capital", "4")]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let place = matches
        .iter()
        .find(|m| m.layer == Layer::PlaceLabels)
        .expect("should match PlaceLabels");
    let kind = place
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("state_capital")));
}

#[test]
fn test_sites_hospital() {
    let tags = Tags::new(&[("amenity", "hospital")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let site = matches
        .iter()
        .find(|m| m.layer == Layer::Sites)
        .expect("should match Sites");
    assert_eq!(site.min_zoom, 14);
    let kind = site
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("hospital")));
}

#[test]
fn test_sites_matches_osm_sports_centre_and_emits_profile_kind() {
    let osm_spelling = Tags::new(&[("leisure", "sports_centre")]);
    let matches = match_element(&osm_spelling, OsmGeomType::ClosedWay);
    let site = matches
        .iter()
        .find(|m| m.layer == Layer::Sites)
        .expect("OSM leisure=sports_centre should match Sites");
    assert_eq!(
        site.attrs
            .iter()
            .find(|(key, _, _)| *key == "kind")
            .unwrap()
            .1,
        AttrValue::Str(Cow::Borrowed("sports_centre")),
    );

    let fixture_spelling = Tags::new(&[("leisure", "sports_center")]);
    let matches = match_element(&fixture_spelling, OsmGeomType::ClosedWay);
    assert!(
        matches.iter().all(|m| m.layer != Layer::Sites),
        "sports_center is the sample schema's misspelling, not the OSM tag value",
    );
}

#[test]
fn test_street_polygon_labels_use_aeroway_key() {
    let aeroway = Tags::new(&[("aeroway", "runway"), ("name", "Runway")]);
    let matches = match_element(&aeroway, OsmGeomType::ClosedWay);
    assert!(
        matches
            .iter()
            .any(|m| m.layer == Layer::StreetsPolygonsLabels),
        "aeroway=runway with a name should get a polygon label",
    );

    let area_aeroway = Tags::new(&[("area:aeroway", "runway"), ("name", "Runway")]);
    let matches = match_element(&area_aeroway, OsmGeomType::ClosedWay);
    assert!(
        matches
            .iter()
            .all(|m| m.layer != Layer::StreetsPolygonsLabels),
        "area:aeroway is the polygon filter key, not the label filter key",
    );
}

#[test]
fn test_dam_line() {
    let tags = Tags::new(&[("waterway", "dam")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let dam = matches
        .iter()
        .find(|m| m.layer == Layer::DamLines)
        .expect("should match DamLines");
    assert_eq!(dam.min_zoom, 12);
}

#[test]
fn test_bridge_polygon() {
    let tags = Tags::new(&[("man_made", "bridge")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let bridge = matches
        .iter()
        .find(|m| m.layer == Layer::Bridges)
        .expect("should match Bridges");
    assert_eq!(bridge.min_zoom, 12);
    let kind = bridge
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("bridge")));
}

#[test]
fn test_oneway_reverse() {
    let tags = Tags::new(&[("highway", "residential"), ("oneway", "-1")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let street = matches
        .iter()
        .find(|m| m.layer == Layer::Streets)
        .expect("should match Streets");
    let ow = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "oneway")
        .expect("should have oneway");
    assert_eq!(ow.1, AttrValue::Bool(true));
    let owr = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "oneway_reverse")
        .expect("should have oneway_reverse");
    assert_eq!(owr.1, AttrValue::Bool(true));
}

#[test]
fn test_place_population_default() {
    let tags = Tags::new(&[("place", "hamlet"), ("name", "Tiny")]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let place = matches
        .iter()
        .find(|m| m.layer == Layer::PlaceLabels)
        .expect("should match PlaceLabels");
    let pop = place
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "population")
        .expect("should have population");
    assert_eq!(pop.1, AttrValue::Int(50));
}

#[test]
fn test_recycling_attrs() {
    let tags = Tags::new(&[
        ("amenity", "recycling"),
        ("recycling:glass_bottles", "yes"),
        ("recycling:paper", "yes"),
    ]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let poi = matches
        .iter()
        .find(|m| m.layer == Layer::Pois)
        .expect("should match Pois");
    let glass = poi
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "recycling:glass_bottles")
        .expect("should have glass_bottles");
    assert_eq!(glass.1, AttrValue::Bool(true));
    let clothes = poi
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "recycling:clothes")
        .expect("should have clothes");
    assert_eq!(clothes.1, AttrValue::Bool(false));
}

#[test]
fn test_street_ref_semicolons() {
    let tags = Tags::new(&[
        ("highway", "motorway"),
        ("ref", "E6;E18"),
        ("name", "Motorveien"),
    ]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let label = matches
        .iter()
        .find(|m| m.layer == Layer::StreetLabels)
        .expect("should match StreetLabels");
    let ref_attr = label
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "ref")
        .expect("should have ref");
    assert_eq!(ref_attr.1, AttrValue::Str(Cow::Borrowed("E6\nE18")));
    let rows = label
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "ref_rows")
        .expect("should have ref_rows");
    assert_eq!(rows.1, AttrValue::Int(2));
    let cols = label
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "ref_cols")
        .expect("should have ref_cols");
    assert_eq!(cols.1, AttrValue::Int(3));
}

#[test]
fn test_motorway_junction() {
    let tags = Tags::new(&[
        ("highway", "motorway_junction"),
        ("ref", "23"),
        ("name", "Exit 23"),
    ]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let pt = matches
        .iter()
        .find(|m| m.layer == Layer::StreetLabelsPoints)
        .expect("should match StreetLabelsPoints");
    assert_eq!(pt.min_zoom, 12);
    let kind = pt
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("motorway_junction")));
}

// -----------------------------------------------------------------------
// YAML spec test - validates against Planetiler's shortbread.spec.yml
// -----------------------------------------------------------------------

fn input_geom_types(geom: &str) -> &'static [OsmGeomType] {
    match geom {
        "point" => &[OsmGeomType::Node],
        "line" => &[OsmGeomType::OpenWay],
        s if s == "polygon" || s.starts_with("POLYGON") => {
            &[OsmGeomType::ClosedWay, OsmGeomType::MultiPolygon]
        }
        other => panic!("unknown input geometry: {other}"),
    }
}

// None means "no zoom given"; a malformed zoom is a broken spec and panics.
#[allow(clippy::unwrap_in_result)]
fn spec_zoom(value: &serde_yaml::Value) -> Option<u8> {
    if value.is_null() {
        return None;
    }
    let zoom = u8::try_from(value.as_u64().expect("integer zoom")).expect("zoom fits in u8");
    assert!(zoom <= MAX_ZOOM, "spec zoom {zoom} exceeds z{MAX_ZOOM}");
    Some(zoom)
}

fn yaml_to_attr_value(value: &serde_yaml::Value) -> AttrValue<'_> {
    use serde_yaml::Value;
    match value {
        Value::Bool(value) => AttrValue::Bool(*value),
        Value::Number(value) => match value.as_i64() {
            Some(value) => AttrValue::Int(value),
            None => AttrValue::Float(value.as_f64().expect("attribute number")),
        },
        Value::String(value) => AttrValue::Str(Cow::Owned(value.clone())),
        _ => panic!("expected a scalar attribute, got {value:?}"),
    }
}

fn spec_area_m2(outputs: &[serde_yaml::Value]) -> f64 {
    // The examples give the measured area: boundary labels in hectares,
    // water polygons and their labels in square metres. Supply it to
    // Hits::finish in square metres to exercise the matcher's area rules;
    // the measurement itself is area_sq_meters, tested with the geometry.
    outputs
        .iter()
        .find_map(|output| {
            let area = output["tags"]["way_area"].as_f64()?;
            match output["layer"].as_str() {
                Some("boundary_labels") => Some(area * 10_000.0),
                Some("water_polygons" | "water_polygons_labels") => Some(area),
                _ => None,
            }
        })
        .unwrap_or(0.0)
}

/// Matches the profile makes that the upstream examples do not list.
///
/// Planetiler's validator feeds a `geometry: polygon` example as a polygon,
/// which can never be a line, so its examples list no line outputs. On real
/// OSM data its reader (and this profile) reads a closed way as both a line
/// and an area unless `area=yes` or `area=no` picks one, so a closed way
/// without an `area` tag also matches every line layer its tags select.
/// The examples tagged `area=yes` therefore have no line extras.
fn known_extra_spec_hits(name: &str, geom: OsmGeomType) -> &'static [(Layer, GeomExpect, u8)] {
    use GeomExpect::Line;
    match (name, geom) {
        // Closed dams and piers without an area tag are also lines.
        ("waterway=dam polygon", OsmGeomType::ClosedWay) => &[(Layer::DamLines, Line, 12)],
        ("man_made=pier polygon", OsmGeomType::ClosedWay) => &[(Layer::PierLines, Line, 12)],
        // A closed pedestrian way without area=yes is also a street line.
        (
            "pedestrian polygon without area=yes gets also interpreted as an polygon",
            OsmGeomType::ClosedWay,
        ) => &[(Layer::Streets, Line, 13), (Layer::StreetLabels, Line, 14)],
        // Closed boundary ways draw no line from their own admin tags; only
        // parent boundary relations do, which these examples cannot carry.
        _ => &[],
    }
}

fn check_spec_attrs(context: &str, output: &serde_yaml::Value, matched: &LayerMatch) {
    let zoom = spec_zoom(&output["at_zoom"]).unwrap_or(MAX_ZOOM);
    let mut attrs = std::collections::BTreeMap::new();
    for attr in matched.attrs.iter().filter(|attr| attr.visible_at(zoom)) {
        let key = attr.key().name();
        assert!(
            attrs.insert(key, attr.value()).is_none(),
            "{context}: duplicate {key} at z{zoom}",
        );
    }
    if let Some(tags) = output["tags"].as_mapping() {
        for (key, value) in tags {
            let key = key.as_str().expect("attribute key");
            let actual = attrs.remove(key);
            let expected = yaml_to_attr_value(value);
            match expected {
                // A missing false flag has the same meaning to the tile consumer.
                AttrValue::Bool(false) if actual.is_none() => {}
                expected => {
                    let equal = match actual {
                        Some(AttrValue::Kind(kind)) => {
                            expected == AttrValue::Str(Cow::Borrowed(kind.name()))
                        }
                        _ => actual == Some(&expected),
                    };
                    assert!(
                        equal,
                        "{context}: {key} at z{zoom}: expected {expected:?}, got {actual:?}",
                    );
                }
            }
        }
    }
    if output["allow_extra_tags"].as_bool() == Some(false) {
        assert!(
            attrs.is_empty(),
            "{context}: extra attributes at z{zoom}: {attrs:?}",
        );
    }
}

fn check_spec_matches(
    name: &str,
    geom: OsmGeomType,
    pairs: &[(&str, &str)],
    mut outputs: &[serde_yaml::Value],
) {
    let tags = &Tags::new(pairs);
    let area_m2 = spec_area_m2(outputs);
    // The sample's boundary line examples carry the admin tags on the way
    // ("TODO from relation" in the sample). The profile draws boundary
    // lines only from parent `type=boundary` relations, so an example that
    // expects one gets its own admin tags as that parent's.
    let expects_line = outputs
        .iter()
        .any(|output| output["layer"].as_str() == Some(Layer::Boundaries.name()));
    let boundary = if expects_line {
        let mut parent = pairs.to_vec();
        parent.push(("type", "boundary"));
        BoundaryMeta::from_relation(&Tags::new(&parent), Profile::Shortbread1_0)
    } else {
        None
    };
    let mut hits =
        super::match_element(tags, geom, boundary, Profile::Shortbread1_0).finish(|| area_m2);
    // A zoom-only expectation asserts no visible feature. A named output's
    // at_zoom selects its attribute snapshot independently of its min_zoom.
    if let [output] = outputs
        && output["layer"].is_null()
    {
        let zoom = spec_zoom(&output["at_zoom"]).expect("zoom-only expectation");
        hits.retain(|hit| hit.min_zoom <= zoom);
        outputs = &[];
    }
    let context = format!("[{name}] {geom:?}");
    let known_extra = known_extra_spec_hits(name, geom);
    let actual_layers: Vec<_> = hits.iter().map(|hit| hit.layer).collect();
    assert_eq!(
        hits.len(),
        outputs.len() + known_extra.len(),
        "{context}: unexpected match count, got {actual_layers:?}",
    );
    for output in outputs {
        let layer_name = output["layer"].as_str().expect("expected layer name");
        let layer = Layer::from_name(layer_name).expect("known layer name");
        let index = hits
            .iter()
            .position(|hit| hit.layer == layer)
            .unwrap_or_else(|| {
                panic!("{context}: missing match for {layer_name}, got {actual_layers:?}")
            });
        let hit = hits.remove(index);
        let context = format!("{context} {layer_name}");
        if let Some(zoom) = spec_zoom(&output["min_zoom"]) {
            let zoom = match (name, layer) {
                // Shortbread 1.0: rail and narrow_gauge "ways with service=*
                // on zoom level 10+, other ways on zoom level 8+". The
                // examples follow Planetiler's sample schema, which inverts
                // the two; the profile follows the spec text.
                ("rail with service", Layer::Streets) => 10,
                ("narrow_gauge without service", Layer::Streets) => 8,
                _ => zoom,
            };
            assert_eq!(hit.min_zoom, zoom, "{context}: minimum zoom");
        }
        if let Some(geometry) = output["geometry"].as_str() {
            let geometry_matches = match geometry {
                "polygon" => hit.geom_expect == GeomExpect::Polygon,
                "line" => hit.geom_expect == GeomExpect::Line,
                "point" if geom == OsmGeomType::Node => hit.geom_expect == GeomExpect::Point,
                "point" => matches!(
                    hit.geom_expect,
                    GeomExpect::PolygonCentroid | GeomExpect::PolygonPointOnSurface
                ),
                other => panic!("{context}: unknown expected geometry {other}"),
            };
            assert!(
                geometry_matches,
                "{context}: expected {geometry}, got {:?}",
                hit.geom_expect,
            );
        }
        check_spec_attrs(&context, output, &hit);
    }
    let extra: Vec<_> = hits
        .iter()
        .map(|hit| (hit.layer, hit.geom_expect, hit.min_zoom))
        .collect();
    assert_eq!(
        extra.as_slice(),
        known_extra,
        "{context}: additional matches"
    );
}

#[test]
fn shortbread_spec_yaml() {
    use serde_yaml::Value;
    let doc: Value = serde_yaml::from_str(include_str!("../tests/fixtures/shortbread.spec.yml"))
        .expect("valid Shortbread spec YAML");
    for case in doc["examples"].as_sequence().expect("examples") {
        let name = case["name"].as_str().expect("example name");
        let input = &case["input"];
        // Ocean features come from the external producer.
        if input["source"].as_str() == Some("ocean") {
            continue;
        }

        let tags: Vec<_> = input["tags"]
            .as_mapping()
            .into_iter()
            .flatten()
            .map(|(key, value)| {
                let key = key.as_str().expect("input tag key");
                let value = match value {
                    Value::String(value) => Cow::Borrowed(value.as_str()),
                    Value::Number(value) => Cow::Owned(value.to_string()),
                    Value::Bool(value) => Cow::Owned(value.to_string()),
                    _ => panic!("[{name}] unsupported input tag {key}: {value:?}"),
                };
                (key, value)
            })
            .collect();
        let tag_refs: Vec<_> = tags
            .iter()
            .map(|(key, value)| (*key, value.as_ref()))
            .collect();
        let output = &case["output"];
        let outputs = match output {
            Value::Sequence(outputs) => outputs.as_slice(),
            Value::Mapping(_) => std::slice::from_ref(output),
            _ => panic!("[{name}] expected output mapping or sequence"),
        };
        let geometry = input["geometry"].as_str().expect("input geometry");
        for &geom in input_geom_types(geometry) {
            check_spec_matches(name, geom, &tag_refs, outputs);
        }
    }
}

#[test]
fn street_attributes_are_visible_at_their_declared_zoom_boundaries() {
    use AttrKey::{Bicycle, Bridge, Horse, Kind, Link, Oneway, OnewayReverse, Tunnel};

    let tags = Tags::new(&[
        ("highway", "primary_link"),
        ("tunnel", "yes"),
        ("bridge", "yes"),
        ("oneway", "-1"),
        ("bicycle", "yes"),
        ("horse", "yes"),
    ]);
    let hits = super::match_element(&tags, OsmGeomType::OpenWay, None, Profile::Shortbread1_0)
        .finish_without_area();
    let [street] = hits.as_slice() else {
        panic!("expected one street match, got {}", hits.len());
    };
    assert_eq!(street.layer, Layer::Streets);
    let z11 = &[Kind, Link, Tunnel, Bridge];
    let z14 = &[
        Kind,
        Link,
        Tunnel,
        Bridge,
        Oneway,
        OnewayReverse,
        Bicycle,
        Horse,
    ];
    let cases: [(u8, &[AttrKey]); 4] = [(10, &[Kind]), (11, z11), (13, z11), (14, z14)];
    for (zoom, expected) in cases {
        let keys: Vec<_> = street
            .attrs
            .iter()
            .filter(|attr| attr.visible_at(zoom))
            .map(Attr::key)
            .collect();
        assert_eq!(keys.as_slice(), expected, "street attributes at z{zoom}");
    }
}

// ---------------------------------------------------------------------------
// Bug regression tests (2026-03-03 audit)
// ---------------------------------------------------------------------------

#[test]
fn test_b1_wetland_with_natural_tag() {
    // B1: natural=wetland + wetland=bog must match land layer as "bog".
    // Previously, the early-return on natural= blocked the wetland= check.
    let tags = Tags::new(&[("natural", "wetland"), ("wetland", "bog")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let land = matches
        .iter()
        .find(|m| m.layer == Layer::Land)
        .expect("natural=wetland + wetland=bog should match Land");
    let kind = land
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind attr");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("bog")));
    assert_eq!(land.min_zoom, 11);
}

#[test]
fn test_b1_all_wetland_subtypes() {
    // All 5 wetland subtypes should match when accompanied by natural=wetland.
    for subtype in &["bog", "marsh", "swamp", "string_bog", "wet_meadow"] {
        let pairs = [("natural", "wetland"), ("wetland", subtype)];
        let tags = Tags::new(&pairs);
        let matches = match_element(&tags, OsmGeomType::ClosedWay);
        let land = matches.iter().find(|m| m.layer == Layer::Land);
        assert!(
            land.is_some(),
            "natural=wetland + wetland={subtype} should match Land"
        );
    }
}

#[test]
fn test_b2_maritime_no() {
    // B2: maritime=no must NOT set maritime=true on boundaries.
    let tags = Tags::new(&[
        ("boundary", "administrative"),
        ("admin_level", "2"),
        ("maritime", "no"),
    ]);
    let matches = match_with_relation(&tags, OsmGeomType::OpenWay, COUNTRY_MEMBER);
    let boundary = matches
        .iter()
        .find(|m| m.layer == Layer::Boundaries)
        .expect("should match Boundaries");
    let maritime = boundary
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "maritime")
        .expect("should have maritime attr");
    assert_eq!(
        maritime.1,
        AttrValue::Bool(false),
        "maritime=no should produce maritime=false"
    );
}

#[test]
fn test_b2_maritime_yes() {
    // Ensure maritime=yes still works.
    let tags = Tags::new(&[
        ("boundary", "administrative"),
        ("admin_level", "2"),
        ("maritime", "yes"),
    ]);
    let matches = match_with_relation(&tags, OsmGeomType::OpenWay, COUNTRY_MEMBER);
    let boundary = matches
        .iter()
        .find(|m| m.layer == Layer::Boundaries)
        .expect("should match Boundaries");
    let maritime = boundary
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "maritime")
        .expect("should have maritime attr");
    assert_eq!(
        maritime.1,
        AttrValue::Bool(true),
        "maritime=yes should produce maritime=true"
    );
}

#[test]
fn test_b5_multipolygon_address() {
    // B5: multipolygon relations with addr:housenumber should produce address features.
    let tags = Tags::new(&[("building", "yes"), ("addr:housenumber", "7")]);
    let matches = match_element(&tags, OsmGeomType::MultiPolygon);
    let addr = matches.iter().find(|m| m.layer == Layer::Addresses);
    assert!(
        addr.is_some(),
        "multipolygon with addr:housenumber should match Addresses"
    );
}

#[test]
fn test_b6_unrecognized_amenity_gets_address() {
    // B6: amenity=parking_entrance is not a POI - address should not be suppressed.
    let tags = Tags::new(&[("amenity", "parking_entrance"), ("addr:housenumber", "5")]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let addr = matches.iter().find(|m| m.layer == Layer::Addresses);
    assert!(
        addr.is_some(),
        "non-POI amenity should not suppress address"
    );
    let poi = matches.iter().find(|m| m.layer == Layer::Pois);
    assert!(poi.is_none(), "parking_entrance is not a POI");
}

#[test]
fn test_b6_office_company_gets_address() {
    // B6: office=company is not a POI - address should not be suppressed.
    let tags = Tags::new(&[("office", "company"), ("addr:housenumber", "10")]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let addr = matches.iter().find(|m| m.layer == Layer::Addresses);
    assert!(addr.is_some(), "office=company should not suppress address");
}

#[test]
fn test_b6_recognized_amenity_still_excludes_address() {
    // Ensure recognized POI values still suppress addresses.
    let tags = Tags::new(&[("amenity", "restaurant"), ("addr:housenumber", "42")]);
    let matches = match_element(&tags, OsmGeomType::Node);
    let addr = matches.iter().find(|m| m.layer == Layer::Addresses);
    assert!(addr.is_none(), "restaurant should suppress address");
    let poi = matches.iter().find(|m| m.layer == Layer::Pois);
    assert!(poi.is_some(), "restaurant should match POI");
}

#[test]
fn test_b7_land_fallthrough_multi_tag() {
    // B7: An element with an unrecognized landuse + recognized leisure should
    // fall through and match via leisure.
    let tags = Tags::new(&[("landuse", "military"), ("leisure", "park")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let land = matches
        .iter()
        .find(|m| m.layer == Layer::Land)
        .expect("landuse=military + leisure=park should match Land via leisure");
    let kind = land
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind attr");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("park")));
}

#[test]
fn test_b7_water_fallthrough_multi_tag() {
    // B7: An element with an unrecognized natural + recognized waterway should
    // fall through and match via waterway.
    let tags = Tags::new(&[("natural", "cliff"), ("waterway", "riverbank")]);
    let matches = match_element(&tags, OsmGeomType::ClosedWay);
    let water = matches
        .iter()
        .find(|m| m.layer == Layer::WaterPolygons)
        .expect("natural=cliff + waterway=riverbank should match WaterPolygons via waterway");
    let kind = water
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("should have kind attr");
    assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed("river")));
}

/// Shortbread 1.0 names both river predicates `river` in water_polygons and
/// its labels; ordinary water and the row order elsewhere stay.
#[test]
fn water_polygon_rivers_follow_shortbread_one() {
    for (pairs, expected) in [
        (&[("waterway", "riverbank")][..], "river"),
        (&[("natural", "water"), ("water", "river")][..], "river"),
        (
            &[("natural", "water"), ("waterway", "riverbank")][..],
            "river",
        ),
        (&[("natural", "water"), ("water", "lake")][..], "water"),
        (&[("natural", "water")][..], "water"),
        (
            &[("natural", "glacier"), ("waterway", "riverbank")][..],
            "glacier",
        ),
        (&[("water", "river")][..], ""),
        // Reservoir and basin beat every other row, as in both reference
        // generators.
        (
            &[("natural", "water"), ("landuse", "reservoir")][..],
            "reservoir",
        ),
        (
            &[
                ("natural", "water"),
                ("water", "river"),
                ("landuse", "basin"),
            ][..],
            "basin",
        ),
        (
            &[("waterway", "riverbank"), ("landuse", "reservoir")][..],
            "reservoir",
        ),
        (&[("natural", "glacier"), ("landuse", "basin")][..], "basin"),
    ] {
        let mut named = pairs.to_vec();
        named.push(("name", "Gudenaa"));
        let tags = Tags::new(&named);
        for geom in [OsmGeomType::ClosedWay, OsmGeomType::MultiPolygon] {
            let matches = match_element(&tags, geom);
            for layer in [Layer::WaterPolygons, Layer::WaterPolygonsLabels] {
                let kind = matches.iter().find(|m| m.layer == layer).map(|m| {
                    m.attrs
                        .iter()
                        .find(|(k, _, _)| *k == "kind")
                        .expect("kind attr")
                        .1
                        .clone()
                });
                let expected =
                    (!expected.is_empty()).then_some(AttrValue::Str(Cow::Borrowed(expected)));
                assert_eq!(kind, expected, "{pairs:?} {geom:?} {layer:?}");
            }
        }
    }
}

#[test]
fn sites_carry_school_and_the_published_sports_centre_kind() {
    for (tag, expected) in [
        (("amenity", "school"), "school"),
        (("leisure", "sports_centre"), "sports_centre"),
    ] {
        let pairs = [tag];
        let tags = Tags::new(&pairs);
        let matches = match_element(&tags, OsmGeomType::ClosedWay);
        let site = matches
            .iter()
            .find(|m| m.layer == Layer::Sites)
            .expect("site match");
        let kind = site
            .attrs
            .iter()
            .find(|(k, _, _)| *k == "kind")
            .expect("kind");
        assert_eq!(kind.1, AttrValue::Str(Cow::Borrowed(expected)));
    }
}

#[test]
fn test_cliff_is_not_a_land_feature() {
    for geom in [OsmGeomType::OpenWay, OsmGeomType::ClosedWay] {
        let matches = match_element(&Tags::new(&[("natural", "cliff")]), geom);
        assert!(matches.iter().all(|m| m.layer != Layer::Land), "{geom:?}");
    }
}

#[test]
fn test_cliff_with_highway_is_only_a_street() {
    let tags = Tags::new(&[("natural", "cliff"), ("highway", "primary")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    assert!(matches.iter().all(|m| m.layer != Layer::Land));

    let street = matches
        .iter()
        .find(|m| m.layer == Layer::Streets)
        .expect("highway should still match Streets");
    let street_kind = street
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("street should have kind");
    assert_eq!(street_kind.1, AttrValue::Str(Cow::Borrowed("primary")));
}

#[test]
fn test_cliff_with_waterway_is_only_a_water_line() {
    let tags = Tags::new(&[("natural", "cliff"), ("waterway", "stream")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    assert!(matches.iter().all(|m| m.layer != Layer::Land));

    let water = matches
        .iter()
        .find(|m| m.layer == Layer::WaterLines)
        .expect("waterway should still match WaterLines");
    let water_kind = water
        .attrs
        .iter()
        .find(|(k, _, _)| *k == "kind")
        .expect("water line should have kind");
    assert_eq!(water_kind.1, AttrValue::Str(Cow::Borrowed("stream")));
}

#[test]
fn layer_tag_rank_orders_strata_and_defaults_malformed_values_to_zero() {
    let rank = |value| layer_tag_rank(Some(value));
    let ground = layer_tag_rank(None);
    assert_eq!(ground, 128);
    assert_eq!(rank("0"), ground);
    assert_eq!(rank(" +1 "), 129);
    assert_eq!(rank("-1"), 127);
    assert_eq!(rank("127"), 255);
    assert_eq!(rank("128"), 255);
    assert_eq!(rank("-128"), 0);
    assert_eq!(rank("-129"), 0);
    assert_eq!(rank("99999999999999999999"), 255);
    assert_eq!(rank("-99999999999999999999"), 0);
    for malformed in [
        "",
        "0.5",
        "1;2",
        "1,2",
        "high",
        "+",
        "99999999999999999999x",
    ] {
        assert_eq!(rank(malformed), ground, "{malformed:?}");
    }
}

#[test]
fn water_lines_rank_by_the_layer_tag_and_their_labels_do_not() {
    let tags = Tags::new(&[("waterway", "river"), ("name", "A"), ("layer", "-2")]);
    let matches = match_element(&tags, OsmGeomType::OpenWay);
    let rank_of = |layer| {
        matches
            .iter()
            .find(|m| m.layer == layer)
            .map(|m| m.paint_rank)
            .expect("layer matched")
    };
    assert_eq!(rank_of(Layer::WaterLines), layer_tag_rank(Some("-2")));
    assert_eq!(rank_of(Layer::WaterLinesLabels), 0);
}

#[test]
fn streets_and_street_polygons_rank_by_the_street_z_order() {
    let rank = |tags: &[(&'static str, &'static str)], geom, layer| {
        match_element(&Tags::new(tags), geom)
            .iter()
            .find(|m| m.layer == layer)
            .map(|m| m.paint_rank)
            .expect("layer matched")
    };
    let street = |tags| rank(tags, OsmGeomType::OpenWay, Layer::Streets);
    // A layer=1 footway paints above a ground motorway, a ground motorway
    // above a layer=-1 one, and a bridge counts one layer step.
    let ground_motorway = street(&[("highway", "motorway")]);
    assert!(street(&[("highway", "footway"), ("layer", "1")]) > ground_motorway);
    assert!(street(&[("highway", "motorway"), ("layer", "-1")]) < ground_motorway);
    assert_eq!(
        street(&[("highway", "motorway"), ("bridge", "yes")]),
        StreetClass::Motorway.paint_rank(1, false, false, false)
    );
    assert_eq!(
        street(&[
            ("highway", "motorway_link"),
            ("layer", "2"),
            ("tunnel", "yes")
        ]),
        StreetClass::Motorway.paint_rank(2, true, true, false)
    );
    // A malformed layer tag is ground.
    assert_eq!(
        street(&[("highway", "motorway"), ("layer", "high")]),
        ground_motorway
    );
    assert_eq!(
        rank(
            &[("highway", "service"), ("area", "yes"), ("layer", "1")],
            OsmGeomType::ClosedWay,
            Layer::StreetPolygons
        ),
        StreetClass::Service.paint_rank(1, false, false, false)
    );
}

type PriorityCase<'a> = (&'a [(&'a str, &'a str)], OsmGeomType, Layer, &'a str, u8);

#[test]
#[allow(clippy::too_many_lines)]
fn test_specific_tag_rows_fall_through_and_keep_priority() {
    // Each case runs in both tag storage orders. The classifier's row order,
    // rather than the first present key or stored tag, determines the result.
    let cases: &[PriorityCase<'_>] = &[
        (
            &[("amenity", "shelter"), ("highway", "bus_stop")],
            OsmGeomType::Node,
            Layer::PublicTransport,
            "bus_stop",
            14,
        ),
        (
            &[("aeroway", "gate"), ("railway", "halt")],
            OsmGeomType::Node,
            Layer::PublicTransport,
            "halt",
            13,
        ),
        (
            &[("amenity", "shelter"), ("railway", "station")],
            OsmGeomType::Node,
            Layer::PublicTransport,
            "station",
            13,
        ),
        (
            &[("aerialway", "unknown"), ("aeroway", "helipad")],
            OsmGeomType::ClosedWay,
            Layer::PublicTransport,
            "helipad",
            13,
        ),
        (
            &[("aeroway", "helipad"), ("amenity", "bus_station")],
            OsmGeomType::Node,
            Layer::PublicTransport,
            "helipad",
            13,
        ),
        (
            &[("aerialway", "station"), ("aeroway", "aerodrome")],
            OsmGeomType::Node,
            Layer::PublicTransport,
            "aerodrome",
            11,
        ),
        (
            &[("aerialway", "station"), ("aeroway", "gate")],
            OsmGeomType::Node,
            Layer::PublicTransport,
            "aerialway_station",
            13,
        ),
        (
            &[("highway", "bus_stop"), ("railway", "station")],
            OsmGeomType::Node,
            Layer::PublicTransport,
            "station",
            13,
        ),
        (
            &[("highway", "unknown"), ("railway", "rail")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "rail",
            8,
        ),
        (
            &[
                ("highway", "unknown"),
                ("railway", "rail"),
                ("service", "siding"),
            ],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "rail",
            10,
        ),
        (
            &[
                ("highway", "unknown"),
                ("railway", "narrow_gauge"),
                ("service", "siding"),
            ],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "narrow_gauge",
            10,
        ),
        (
            &[("railway", "narrow_gauge")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "narrow_gauge",
            8,
        ),
        (
            &[("railway", "narrow_gauge"), ("service", "")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "narrow_gauge",
            8,
        ),
        (
            &[("railway", "rail"), ("service", "")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "rail",
            8,
        ),
        (
            &[("aeroway", "gate"), ("railway", "tram")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "tram",
            10,
        ),
        (
            &[("highway", "unknown"), ("aeroway", "runway")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "runway",
            11,
        ),
        (
            &[("highway", "primary"), ("aeroway", "runway")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "primary",
            8,
        ),
        (
            &[("aeroway", "runway"), ("railway", "rail")],
            OsmGeomType::OpenWay,
            Layer::Streets,
            "runway",
            11,
        ),
        (
            &[("area:aeroway", "other"), ("highway", "pedestrian")],
            OsmGeomType::ClosedWay,
            Layer::StreetPolygons,
            "pedestrian",
            14,
        ),
        (
            &[("area:aeroway", "taxiway"), ("highway", "service")],
            OsmGeomType::ClosedWay,
            Layer::StreetPolygons,
            "taxiway",
            13,
        ),
        (
            &[
                ("area:aeroway", "other"),
                ("highway", "pedestrian"),
                ("name", "Square"),
            ],
            OsmGeomType::ClosedWay,
            Layer::StreetsPolygonsLabels,
            "pedestrian",
            14,
        ),
        (
            &[("aeroway", "runway"), ("name", "Runway")],
            OsmGeomType::ClosedWay,
            Layer::StreetsPolygonsLabels,
            "runway",
            14,
        ),
        (
            &[
                ("highway", "unknown"),
                ("railway", "rail"),
                ("name", "Rail"),
            ],
            OsmGeomType::OpenWay,
            Layer::StreetLabels,
            "rail",
            10,
        ),
        (
            &[
                ("highway", "unknown"),
                ("aeroway", "runway"),
                ("name", "Runway"),
            ],
            OsmGeomType::OpenWay,
            Layer::StreetLabels,
            "runway",
            11,
        ),
        (
            &[("aeroway", "gate"), ("railway", "tram"), ("name", "Tram")],
            OsmGeomType::OpenWay,
            Layer::StreetLabels,
            "tram",
            10,
        ),
        (
            &[
                ("aeroway", "taxiway"),
                ("railway", "rail"),
                ("name", "Taxiway"),
            ],
            OsmGeomType::OpenWay,
            Layer::StreetLabels,
            "taxiway",
            13,
        ),
        (
            &[
                ("highway", "primary"),
                ("aeroway", "runway"),
                ("name", "Road"),
            ],
            OsmGeomType::OpenWay,
            Layer::StreetLabels,
            "primary",
            12,
        ),
        (
            &[
                ("military", "other"),
                ("leisure", "other"),
                ("landuse", "other"),
                ("amenity", "hospital"),
            ],
            OsmGeomType::ClosedWay,
            Layer::Sites,
            "hospital",
            14,
        ),
        (
            &[("military", "danger_area"), ("amenity", "hospital")],
            OsmGeomType::ClosedWay,
            Layer::Sites,
            "danger_area",
            14,
        ),
    ];
    for &(pairs, geom, layer, kind, zoom) in cases {
        for reverse in [false, true] {
            let mut pairs = pairs.to_vec();
            if reverse {
                pairs.reverse();
            }
            let tags = Tags::new(&pairs);
            let matches = match_element(&tags, geom);
            let hits: Vec<_> = matches.iter().filter(|m| m.layer == layer).collect();
            assert_eq!(hits.len(), 1, "{pairs:?}: {layer:?}");
            assert_eq!(hits[0].min_zoom, zoom, "{pairs:?}");
            assert_eq!(
                hits[0]
                    .attrs
                    .iter()
                    .find(|(key, _, _)| *key == "kind")
                    .unwrap()
                    .1,
                AttrValue::Str(Cow::Borrowed(kind)),
                "{pairs:?}",
            );
        }
    }
}

#[test]
fn test_unlisted_values_do_not_create_layer_matches() {
    let tags = Tags::new(&[
        ("aerialway", "unknown"),
        ("aeroway", "unknown"),
        ("area:aeroway", "unknown"),
        ("amenity", "unknown"),
        ("highway", "unknown"),
        ("railway", "unknown"),
        ("military", "unknown"),
        ("leisure", "unknown"),
        ("landuse", "unknown"),
        ("name", "Unknown"),
    ]);
    for geom in [
        OsmGeomType::Node,
        OsmGeomType::OpenWay,
        OsmGeomType::ClosedWay,
    ] {
        let matches = match_element(&tags, geom);
        for layer in [
            Layer::PublicTransport,
            Layer::Streets,
            Layer::StreetLabels,
            Layer::StreetPolygons,
            Layer::StreetsPolygonsLabels,
            Layer::Sites,
        ] {
            assert!(
                matches.iter().all(|m| m.layer != layer),
                "{geom:?}: {layer:?}"
            );
        }
    }
}

#[test]
fn closed_way_area_tag_picks_the_line_or_area_reading() {
    let layers = |extra: &[(&'static str, &'static str)]| {
        let mut pairs = vec![("highway", "pedestrian"), ("name", "Plaza")];
        pairs.extend_from_slice(extra);
        let mut layers: Vec<_> = match_element(&Tags::new(&pairs), OsmGeomType::ClosedWay)
            .iter()
            .map(|m| m.layer)
            .collect();
        layers.sort_by_key(|layer| *layer as u8);
        layers
    };
    assert_eq!(
        layers(&[]),
        [
            Layer::Streets,
            Layer::StreetPolygons,
            Layer::StreetLabels,
            Layer::StreetsPolygonsLabels,
        ]
    );
    assert_eq!(
        layers(&[("area", "yes")]),
        [Layer::StreetPolygons, Layer::StreetsPolygonsLabels]
    );
    assert_eq!(
        layers(&[("area", "no")]),
        [Layer::Streets, Layer::StreetLabels]
    );
    // Open ways and relations ignore the tag.
    let open = Tags::new(&[("highway", "pedestrian"), ("area", "yes")]);
    assert!(
        match_element(&open, OsmGeomType::OpenWay)
            .iter()
            .any(|m| m.layer == Layer::Streets)
    );
    let relation = Tags::new(&[("building", "yes"), ("area", "no")]);
    assert!(
        match_element(&relation, OsmGeomType::MultiPolygon)
            .iter()
            .any(|m| m.layer == Layer::Buildings)
    );
}

#[test]
fn an_area_yes_boundary_member_keeps_only_its_relation_line() {
    let own = Tags::new(&[
        ("boundary", "administrative"),
        ("admin_level", "2"),
        ("area", "yes"),
        ("maritime", "yes"),
    ]);
    // A ring, and a source-closed way too short to be one, alike.
    for geom in [OsmGeomType::ClosedWay, OsmGeomType::OpenWay] {
        let lines = |meta| {
            super::match_way(&own, geom, true, meta, Profile::Shortbread1_0)
                .into_provisional()
                .into_iter()
                .filter(|m| m.layer == Layer::Boundaries)
                .collect::<Vec<_>>()
        };
        assert!(lines(None).is_empty(), "area=yes forbids its own line");
        let state = BoundaryMeta {
            min_admin_level: Some(AdminLevel::State),
            disputed: false,
        };
        let found = lines(Some(state));
        assert_eq!(found.len(), 1, "one relation line");
        let line = &found[0];
        assert_eq!(line.min_zoom, 7, "the relation level, not the way's own");
        assert!(
            line.attrs
                .iter()
                .any(|a| a.key() == AttrKey::AdminLevel && a.value() == &AttrValue::Int(4))
        );
        assert!(
            line.attrs
                .iter()
                .any(|a| a.key() == AttrKey::Maritime && a.value() == &AttrValue::Bool(true))
        );
    }
}

#[test]
fn water_polygons_and_labels_carry_the_measured_way_area() {
    let tags = Tags::new(&[("natural", "water"), ("name", "Lake")]);
    for geom in [OsmGeomType::ClosedWay, OsmGeomType::MultiPolygon] {
        let hits =
            super::match_element(&tags, geom, None, Profile::Shortbread1_0).finish(|| 1234.5);
        for layer in [Layer::WaterPolygons, Layer::WaterPolygonsLabels] {
            let hit = hits.iter().find(|m| m.layer == layer).expect("water match");
            assert!(
                hit.attrs
                    .iter()
                    .any(|a| a.key() == AttrKey::WayArea && a.value() == &AttrValue::Float(1234.5)),
                "{layer:?} {geom:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Shortbread 1.1
// ---------------------------------------------------------------------------

const V10: Profile = Profile::Shortbread1_0;
const V11: Profile = Profile::Shortbread1_1;

fn layer_of(matches: &[TestMatch], layer: Layer) -> Option<&TestMatch> {
    matches.iter().find(|m| m.layer == layer)
}

/// The string value and first zoom of `key`, if emitted.
fn str_attr<'m>(m: &'m TestMatch, key: &str) -> Option<(&'m str, u8)> {
    m.attrs.iter().find_map(|(k, v, z)| {
        (*k == key).then(|| match v {
            AttrValue::Str(s) => (s.as_ref(), *z),
            AttrValue::Kind(kind) => (kind.name(), *z),
            other => panic!("{key} is not a string: {other:?}"),
        })
    })
}

#[test]
fn v11_pois_add_fuel_and_park_and_move_playground_and_dog_park() {
    let node = OsmGeomType::Node;
    for (key, value, in_10, in_11) in [
        ("amenity", "fuel", false, true),
        ("leisure", "park", false, true),
        ("amenity", "playground", true, false),
        ("amenity", "dog_park", true, false),
        ("leisure", "playground", false, true),
        ("leisure", "dog_park", false, true),
    ] {
        let pairs = [(key, value), ("addr:housenumber", "3")];
        let tags = Tags::new(&pairs);
        for (profile, is_poi) in [(V10, in_10), (V11, in_11)] {
            let matches = match_profiled(&tags, node, None, profile);
            let poi = layer_of(&matches, Layer::Pois);
            assert_eq!(poi.is_some(), is_poi, "{key}={value} {profile}");
            if let Some(poi) = poi {
                assert_eq!(str_attr(poi, key).map(|(v, _)| v), Some(value));
            }
            // Addresses are the negation of pois, under the same profile.
            assert_eq!(
                layer_of(&matches, Layer::Addresses).is_some(),
                !is_poi,
                "{key}={value} {profile}"
            );
        }
    }
    // A moved category leaves the element a POI by another listed key.
    let tags = Tags::new(&[
        ("amenity", "playground"),
        ("shop", "supermarket"),
        ("addr:housenumber", "3"),
    ]);
    let matches = match_profiled(&tags, node, None, V11);
    let poi = layer_of(&matches, Layer::Pois).expect("still a shop");
    assert!(str_attr(poi, "amenity").is_none());
    assert!(layer_of(&matches, Layer::Addresses).is_none());
}

#[test]
fn v11_water_lines_add_drain_at_z14() {
    let line = OsmGeomType::OpenWay;
    let unnamed = Tags::new(&[("waterway", "drain")]);
    let named = Tags::new(&[("waterway", "drain"), ("name", "Grøft")]);
    assert!(layer_of(&match_profiled(&named, line, None, V10), Layer::WaterLines).is_none());
    let unnamed = match_profiled(&unnamed, line, None, V11);
    let drain = layer_of(&unnamed, Layer::WaterLines).expect("a drain line");
    assert_eq!(drain.min_zoom, 14);
    assert_eq!(str_attr(drain, "kind").map(|(v, _)| v), Some("drain"));
    assert!(layer_of(&unnamed, Layer::WaterLinesLabels).is_none());
    let named = match_profiled(&named, line, None, V11);
    assert_eq!(
        layer_of(&named, Layer::WaterLines).map(|m| m.min_zoom),
        Some(14)
    );
    assert_eq!(
        layer_of(&named, Layer::WaterLinesLabels).map(|m| m.min_zoom),
        Some(14)
    );
}

#[test]
fn v11_streets_carry_normalized_access_from_z13() {
    let line = OsmGeomType::OpenWay;
    let tags = Tags::new(&[
        ("highway", "residential"),
        ("motorcar", "destination"),
        ("bicycle", "designated"),
        ("foot", "yes"),
        ("horse", "private"),
    ]);
    let v10 = match_profiled(&tags, line, None, V10);
    let street = layer_of(&v10, Layer::Streets).expect("street");
    assert_eq!(str_attr(street, "bicycle"), Some(("designated", 14)));
    assert_eq!(str_attr(street, "horse"), Some(("private", 14)));
    assert!(str_attr(street, "motorcar").is_none() && str_attr(street, "foot").is_none());

    let v11 = match_profiled(&tags, line, None, V11);
    let street = layer_of(&v11, Layer::Streets).expect("street");
    assert_eq!(str_attr(street, "motorcar"), Some(("limited", 13)));
    assert_eq!(str_attr(street, "bicycle"), Some(("yes", 13)));
    assert_eq!(str_attr(street, "foot"), Some(("yes", 13)));
    assert_eq!(str_attr(street, "horse"), Some(("no", 13)));
    // The road itself still starts at its class zoom.
    assert_eq!(street.min_zoom, 12);
}

#[test]
fn v11_access_falls_back_along_each_chain() {
    let line = OsmGeomType::OpenWay;
    let access = |pairs: &[(&str, &str)], key: &str| -> Option<String> {
        let matches = match_profiled(&Tags::new(pairs), line, None, V11);
        let street = layer_of(&matches, Layer::Streets).expect("street");
        str_attr(street, key).map(|(v, _)| v.to_owned())
    };
    let track = ("highway", "track");
    for key in ["motorcar", "bicycle", "foot", "horse"] {
        assert_eq!(
            access(&[track, ("access", "permissive")], key).as_deref(),
            Some("yes")
        );
        assert_eq!(access(&[track], key), None, "absent without tags");
        assert_eq!(access(&[track, ("access", "unknown")], key), None);
    }
    let mixed = [
        track,
        ("access", "yes"),
        ("vehicle", "no"),
        ("motor_vehicle", "forestry"),
    ];
    assert_eq!(access(&mixed, "motorcar").as_deref(), Some("limited"));
    assert_eq!(access(&mixed, "bicycle").as_deref(), Some("no"));
    assert_eq!(access(&mixed, "foot").as_deref(), Some("yes"));
    // An unmapped value is skipped, not taken.
    let skipped = [
        track,
        ("motorcar", "unknown"),
        ("motor_vehicle", "private"),
        ("access", "yes"),
    ];
    assert_eq!(access(&skipped, "motorcar").as_deref(), Some("no"));
}

#[test]
fn v11_access_is_only_on_the_highway_identity() {
    let line = OsmGeomType::OpenWay;
    for pairs in [
        &[("railway", "rail"), ("access", "private")][..],
        &[("aeroway", "runway"), ("access", "private")],
        // An unlisted highway value leaves the railway identity.
        &[
            ("highway", "construction"),
            ("railway", "tram"),
            ("access", "no"),
        ],
    ] {
        let matches = match_profiled(&Tags::new(pairs), line, None, V11);
        let street = layer_of(&matches, Layer::Streets).expect("a streets feature");
        for key in ["motorcar", "bicycle", "foot", "horse"] {
            assert!(str_attr(street, key).is_none(), "{pairs:?} {key}");
        }
    }
    // A listed highway wins the row even beside a railway tag.
    let both = Tags::new(&[
        ("highway", "service"),
        ("railway", "tram"),
        ("access", "no"),
    ]);
    let matches = match_profiled(&both, line, None, V11);
    let street = layer_of(&matches, Layer::Streets).expect("street");
    assert_eq!(str_attr(street, "foot").map(|(v, _)| v), Some("no"));
}

#[test]
fn v11_disputed_level_3_no_longer_marks_an_administrative_line() {
    let admin = [
        ("type", "boundary"),
        ("boundary", "administrative"),
        ("admin_level", "2"),
    ];
    let disputed3 = [
        ("type", "boundary"),
        ("boundary", "disputed"),
        ("admin_level", "3"),
    ];
    for (profile, expected) in [(V10, true), (V11, false)] {
        let mut meta = BoundaryMeta::from_relation(&Tags::new(&admin), profile).expect("admin");
        if let Some(d) = BoundaryMeta::from_relation(&Tags::new(&disputed3), profile) {
            meta.fold_relation(d);
        }
        let matches = match_profiled(&Tags::new(&[]), OsmGeomType::OpenWay, Some(meta), profile);
        let line = layer_of(&matches, Layer::Boundaries).expect("the admin line");
        let disputed = line
            .attrs
            .iter()
            .find(|(k, _, _)| *k == "disputed")
            .map(|(_, v, _)| v.clone());
        assert_eq!(disputed, Some(AttrValue::Bool(expected)), "{profile}");
    }
}

#[test]
fn v11_names_accompany_a_name() {
    let node = OsmGeomType::Node;
    // A POI needs no name, so its translations show the rule.
    let poi = Tags::new(&[("amenity", "cafe"), ("name:en", "Cafe")]);
    let v10 = match_profiled(&poi, node, None, V10);
    let v11 = match_profiled(&poi, node, None, V11);
    assert!(str_attr(layer_of(&v10, Layer::Pois).expect("poi"), "name_en").is_some());
    assert!(str_attr(layer_of(&v11, Layer::Pois).expect("poi"), "name_en").is_none());
}

#[test]
fn only_streets_fields_differ_between_profiles() {
    for layer in Layer::ALL {
        assert_eq!(
            layer.fields_are_profile_independent(),
            layer != Layer::Streets,
            "{}",
            layer.name()
        );
    }
    let v10: Vec<_> = Layer::Streets.allowed_keys(V10).to_vec();
    let mut v11: Vec<_> = Layer::Streets.allowed_keys(V11).to_vec();
    v11.retain(|k| !matches!(k, AttrKey::Motorcar | AttrKey::Foot));
    assert_eq!(v10, v11, "1.1 adds motorcar and foot and keeps the rest");
}
