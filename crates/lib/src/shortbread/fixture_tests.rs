use super::*;
use serde_yaml::Value;

type Tag<'a> = (&'a str, Cow<'a, str>);
type Case<'a> = Vec<Tag<'a>>;

fn merge<'a>(left: &[Tag<'a>], right: &[Tag<'a>]) -> Option<Case<'a>> {
    let mut merged = left.to_vec();
    for (key, value) in right {
        match merged.iter().find(|(other, _)| other == key) {
            Some((_, other)) if other != value => return None,
            Some(_) => {}
            None => merged.push((key, value.clone())),
        }
    }
    Some(merged)
}

fn tag_cases<'a>(key: &'a str, value: &'a Value, vocabulary: &[Case<'a>]) -> Vec<Case<'a>> {
    let values = value
        .as_sequence()
        .map_or(std::slice::from_ref(value), Vec::as_slice);
    let mut cases = Vec::new();
    for value in values {
        match value {
            Value::String(s) if s == "__any__" => {
                let known: Vec<_> = vocabulary
                    .iter()
                    .flatten()
                    .filter(|(k, _)| *k == key)
                    .map(|(_, v)| vec![(key, v.clone())])
                    .collect();
                if known.is_empty() {
                    cases.push(vec![(key, Cow::Borrowed("yes"))]);
                } else {
                    cases.extend(known);
                }
            }
            Value::String(s) if s.ends_with('%') => {
                let prefix = s.trim_end_matches('%');
                let matches: Vec<_> = vocabulary
                    .iter()
                    .flatten()
                    .filter(|(k, v)| *k == key && v.starts_with(prefix))
                    .map(|(_, v)| vec![(key, v.clone())])
                    .collect();
                assert!(!matches.is_empty(), "no feature values match {key}={s}");
                cases.extend(matches);
            }
            Value::String(s) => cases.push(vec![(key, Cow::Borrowed(s))]),
            Value::Number(n) => cases.push(vec![(key, Cow::Owned(n.to_string()))]),
            Value::Bool(b) => cases.push(vec![(key, Cow::Owned(b.to_string()))]),
            _ => panic!("unsupported fixture value for {key}: {value:?}"),
        }
    }
    cases
}

// Generate witnesses for each alternative in the fixture's tag filters.
// A negated filter is satisfied by leaving its keys absent from the witness.
fn filter_cases<'a>(filter: &'a Value, all: bool, vocabulary: &[Case<'a>]) -> Vec<Case<'a>> {
    let parts: Vec<_> = match filter {
        Value::Mapping(map) => map
            .iter()
            .map(|(key, value)| match key.as_str().expect("filter key") {
                "__all__" => filter_cases(value, true, vocabulary),
                "__not__" => vec![Vec::new()],
                key => tag_cases(key, value, vocabulary),
            })
            .collect(),
        Value::Sequence(seq) => seq
            .iter()
            .map(|part| filter_cases(part, false, vocabulary))
            .collect(),
        _ => panic!("unsupported fixture filter: {filter:?}"),
    };
    if all {
        parts.into_iter().fold(vec![Vec::new()], |combined, part| {
            combined
                .iter()
                .flat_map(|left| part.iter().filter_map(move |right| merge(left, right)))
                .collect()
        })
    } else {
        parts.into_iter().flatten().collect()
    }
}

// An override or attribute condition may specify only part of the input
// needed by the layer. Prefer an include case that adds the fewest tags.
fn complete<'a>(case: &[Tag<'a>], included: &[Case<'a>]) -> Case<'a> {
    included
        .iter()
        .filter_map(|base| merge(case, base))
        .min_by_key(Vec::len)
        .unwrap_or_else(|| panic!("fixture condition is incompatible with the layer: {case:?}"))
}

fn layer_matches(
    layer: Layer,
    geom: OsmGeomType,
    case: &[Tag<'_>],
    area_m2: f64,
) -> Vec<LayerMatch<'static>> {
    let mut tags: Vec<_> = case
        .iter()
        .map(|(key, value)| (*key, value.as_ref()))
        .collect();
    if !tags.iter().any(|(key, _)| *key == "name") {
        tags.push(("name", "Fixture label"));
    }
    match_element(&Tags::new(&tags), geom, None)
        .into_owned()
        .finish(|| area_m2)
        .into_iter()
        .filter(|hit| hit.layer == layer)
        .collect()
}

fn require_layer_match(
    layer: Layer,
    geom: OsmGeomType,
    case: &[Tag<'_>],
    area_m2: f64,
) -> LayerMatch<'static> {
    let [hit] = layer_matches(layer, geom, case, area_m2)
        .try_into()
        .unwrap_or_else(|hits: Vec<_>| {
            panic!(
                "{layer:?} {geom:?} {case:?}: expected one hit, got {}",
                hits.len(),
            )
        });
    hit
}

// Shortbread 1.0 POI values the compiled profile does not match. Their
// current behavior is asserted so a change to the POI lists is deliberate.
fn missing_poi(key: &str, value: &str) -> bool {
    matches!(
        (key, value),
        (
            "amenity",
            "car_rental"
                | "car_wash"
                | "dog_park"
                | "food_court"
                | "grave_yard"
                | "playground"
                | "public_building"
        ) | ("leisure", "stadium" | "swimming_pool" | "water_park")
            | (
                "man_made",
                "surveillance" | "wastewater_plant" | "water_works" | "watermill"
            )
            | (
                "shop",
                "dry_cleaning" | "general" | "newsagent" | "travel_agency" | "video"
            )
            | (
                "tourism",
                "bed_and_breakfast" | "chalet" | "theme_park" | "zoo"
            )
    )
}

fn has_tag(case: &[Tag<'_>], key: &str, value: &str) -> bool {
    case.iter().any(|(k, v)| *k == key && v.as_ref() == value)
}

/// The sample-schema zoom overrides the profile deliberately does not
/// follow.
///
/// The sample puts `rail` and `narrow_gauge` with a non-empty `service` at
/// z8 and the rest at z10. Shortbread 1.0 says the opposite in plain words,
/// "ways with service=* on zoom level 10+, other ways on zoom level 8+",
/// and the Shortbread authors' Tilemaker profile implements that reading,
/// so the profile follows the text: missing or empty service z8, any other
/// value z10.
///
/// The sample also gives water_polygons_labels the `water_zoom_overrides`
/// anchor it shares with water_polygons, where it raises dock and canal from
/// the z4 default to z10; on the label layer, default z14, the same anchor
/// lowers them to z10 instead. Shortbread 1.0 states no zoom for this layer
/// and Tilemaker's Shortbread config labels all water polygons from z14, so
/// the profile floors every water polygon label at z14. Every other override
/// is followed as written, Shortbread 1.0 agreeing with the sample on link
/// roads, sand and beach, and capitals of every settlement place.
fn expected_zoom(layer: Layer, zoom: u8, case: &[Tag<'_>]) -> u8 {
    let rail_kind = has_tag(case, "railway", "rail") || has_tag(case, "railway", "narrow_gauge");
    match layer {
        Layer::WaterPolygonsLabels => 14,
        Layer::Streets if rail_kind => {
            let service = case
                .iter()
                .any(|(k, v)| *k == "service" && !v.as_ref().is_empty());
            if service { 10 } else { 8 }
        }
        _ => zoom,
    }
}

fn check_zoom_overrides(layer: Layer, geom: OsmGeomType, min_zoom: &Value, included: &[Case<'_>]) {
    let Some(overrides) = min_zoom["overrides"].as_mapping() else {
        return;
    };
    for (zoom, predicate) in overrides {
        let zoom = fixture_zoom(zoom).expect("override zoom");
        let (cases, area) = if let Some(expr) = predicate.as_str() {
            assert_eq!(layer, Layer::BoundaryLabels);
            let area = match expr {
                "${ feature.tags[\"admin_level\"] == \"2\" && feature.area(\"km2\") >= 2e6 }" => {
                    2e12
                }
                "${ feature.area(\"km2\") >= 7e5 }" => 7e11,
                "${ feature.area(\"km2\") >= 1e5 }" => 1e11,
                _ => panic!("unhandled boundary label override: {expr}"),
            };
            (vec![vec![("admin_level", Cow::Borrowed("2"))]], area)
        } else {
            (filter_cases(predicate, false, included), 0.0)
        };
        for case in cases {
            let case = complete(&case, included);
            let hit = require_layer_match(layer, geom, &case, area);
            assert_eq!(
                hit.min_zoom,
                expected_zoom(layer, zoom, &case),
                "{layer:?} {geom:?}: {case:?}",
            );
        }
    }
}

fn expected_attribute_zoom(layer: Layer, key: &str, fixture_zoom: u8) -> u8 {
    match (layer, key, fixture_zoom) {
        // Water flags are visible as soon as the line is visible, including
        // at z9 and z10. Shortbread 1.0 gives water_lines tunnel and bridge
        // no zoom; the sample schema's z11 comes from an attribute anchor it
        // shares with streets, whose comment calls the gate "not relevant
        // for water". Only streets gates them at z11, as the schema says.
        (Layer::WaterLines, "tunnel" | "bridge", 11) => 0,
        // Water labels already start at z12 or later.
        (Layer::WaterLinesLabels, "tunnel" | "bridge", 11) => 0,
        // Street polygons already start at z11 or later.
        (Layer::StreetPolygons, "tunnel" | "bridge", 11) => 0,
        // The streets layer floor already makes the rail attribute's z5 gate redundant.
        (Layer::Streets, "rail", 5) => 0,
        _ => fixture_zoom,
    }
}

fn check_attribute_filters(
    layer: Layer,
    geom: OsmGeomType,
    feature: &Value,
    included: &[Case<'_>],
) {
    let Some(attributes) = feature["attributes"].as_sequence() else {
        return;
    };
    for attr in attributes {
        let condition = &attr["include_when"];
        let zoom = fixture_zoom(&attr["min_zoom"]);
        let cases = if !condition.is_null() {
            filter_cases(condition, false, included)
        } else if zoom.is_some() {
            vec![Vec::new()]
        } else {
            continue;
        };
        let key = attr["key"].as_str().expect("attribute key");
        let source_key = attr["tag_value"].as_str().unwrap_or(key);
        let expected_zoom = expected_attribute_zoom(layer, key, zoom.unwrap_or(0));
        for case in cases {
            if layer == Layer::Pois && case.iter().any(|(k, v)| missing_poi(k, v)) {
                continue; // Already checked that the feature itself is absent.
            }
            let mut case = complete(&case, included);
            if !case.iter().any(|(k, _)| *k == source_key) {
                case.push((source_key, Cow::Borrowed("sample")));
            }
            let hit = require_layer_match(layer, geom, &case, 0.0);
            let attrs: Vec<_> = hit.attrs.iter().filter(|a| a.key().name() == key).collect();
            let [actual] = attrs.as_slice() else {
                panic!("{layer:?} {geom:?} {case:?}: expected one {key} attribute");
            };
            assert_eq!(
                actual.min_zoom(),
                expected_zoom,
                "{layer:?} {geom:?} {case:?}: {key} minimum zoom",
            );
        }
    }
}

// None means "no zoom given"; a malformed zoom is a broken fixture and panics.
#[allow(clippy::unwrap_in_result)]
fn fixture_zoom(value: &Value) -> Option<u8> {
    if value.is_null() {
        return None;
    }
    let zoom = u8::try_from(value.as_u64().expect("integer zoom")).expect("zoom fits in u8");
    assert!(zoom <= MAX_ZOOM, "fixture zoom {zoom} exceeds z{MAX_ZOOM}");
    Some(zoom)
}

fn check_feature(layer: Layer, geom: OsmGeomType, feature: &Value) {
    let included = filter_cases(&feature["include_when"], false, &[]);
    assert!(!included.is_empty(), "{layer:?} has no inclusion cases");
    for case in &included {
        let absent = layer == Layer::Pois
            && case.iter().any(|(key, value)| missing_poi(key, value))
            || layer == Layer::Sites && has_tag(case, "leisure", "sports_center");
        let hits = layer_matches(layer, geom, case, 0.0);
        assert_eq!(
            hits.len(),
            usize::from(!absent),
            "{layer:?} {geom:?}: {case:?}",
        );
        if layer == Layer::BoundaryLabels {
            let default_zoom = fixture_zoom(&feature["min_zoom"]["default_value"])
                .expect("boundary label default zoom");
            assert_eq!(
                hits[0].min_zoom, default_zoom,
                "{layer:?} {geom:?}: {case:?}",
            );
        }
        if layer == Layer::Sites && absent {
            let osm_spelling = vec![("leisure", Cow::Borrowed("sports_centre"))];
            require_layer_match(layer, geom, &osm_spelling, 0.0);
        }
    }
    check_zoom_overrides(layer, geom, &feature["min_zoom"], &included);
    check_attribute_filters(layer, geom, feature, &included);
}

#[test]
fn profile_covers_upstream_filters_and_zoom_overrides() {
    let doc: Value = serde_yaml::from_str(include_str!("../../tests/fixtures/shortbread.yml"))
        .expect("valid Shortbread YAML");
    let layers = doc["layers"].as_sequence().expect("fixture layers");
    let mut covered = [false; LAYER_COUNT];
    for layer in layers {
        let id = layer["id"].as_str().expect("fixture layer id");
        let layer_id = Layer::from_name(id).unwrap_or_else(|| panic!("no profile row for {id}"));
        assert!(
            !std::mem::replace(&mut covered[layer_id as usize], true),
            "{id}"
        );
        for feature in layer["features"]
            .as_sequence()
            .expect("fixture layer features")
        {
            if feature["source"].as_str() == Some("ocean") {
                assert!(matches!(&layer_id.spec().matcher, Matcher::External));
                continue;
            }
            let geometry = feature["geometry"].as_str().expect("feature geometry");
            let geometries: &[OsmGeomType] = match geometry {
                "point" => &[OsmGeomType::Node],
                "line" => &[OsmGeomType::OpenWay],
                "polygon"
                | "polygon_centroid"
                | "polygon_centroid_if_convex"
                | "polygon_point_on_surface" => {
                    &[OsmGeomType::ClosedWay, OsmGeomType::MultiPolygon]
                }
                geom => panic!("unknown feature geometry: {geom}"),
            };
            for &geom in geometries {
                check_feature(layer_id, geom, feature);
            }
        }
    }
    assert!(covered.into_iter().all(|covered| covered));
}

#[test]
fn row_dispatch_preserves_hit_order_and_duplicate_value_policy() {
    let tags = Tags::new(&[
        ("natural", "unknown"),
        ("natural", "water"),
        ("natural", "cliff"),
        ("waterway", "canal"),
        ("waterway", "dam"),
        ("man_made", "unknown"),
        ("man_made", "pier"),
        ("name:de", "Test auf Deutsch"),
        ("name", "Test"),
        ("name:en", "Test in English"),
        ("tunnel", "yes"),
        ("bridge", "yes"),
        ("landuse", "forest"),
    ]);
    let hits = match_element(&tags, OsmGeomType::ClosedWay, None).into_provisional();
    let order: Vec<_> = hits
        .iter()
        .map(|m| (m.layer, m.geom_expect, m.min_zoom))
        .collect();
    assert_eq!(
        order,
        [
            (Layer::WaterPolygons, GeomExpect::Polygon, 10),
            (Layer::WaterPolygonsLabels, GeomExpect::PolygonCentroid, 14),
            (Layer::WaterLines, GeomExpect::Line, 9),
            (Layer::WaterLinesLabels, GeomExpect::Line, 12),
            (Layer::DamLines, GeomExpect::Line, 12),
            (Layer::DamPolygons, GeomExpect::Polygon, 12),
            (Layer::Land, GeomExpect::Polygon, 7),
            (Layer::Land, GeomExpect::Line, 12),
        ],
    );
    assert_eq!(hits[0].attrs[0].value().as_str(), Some("canal"));
    let label_keys: Vec<_> = hits[3].attrs.iter().map(Attr::key).collect();
    assert_eq!(
        label_keys,
        [
            AttrKey::Kind,
            AttrKey::Name,
            AttrKey::NameEn,
            AttrKey::NameDe,
            AttrKey::Tunnel,
            AttrKey::Bridge,
        ]
    );
}
