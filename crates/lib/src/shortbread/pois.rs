//! Point of interest tag matching for the Shortbread schema.
//!
//! Value lists such as `AMENITY_VALUES` are searched with linear `.contains()`
//! after the element's relevant tag key is found. Profiling found tag matching
//! was a small part of the run. The lists fit in L1 cache, and hits are rare
//! enough that binary search or a perfect hash would save little.
//!
//! The lists are not Shortbread 1.0's. They hold values the schema lacks
//! (`amenity=parking`, `charging_station`, `fuel` and others; charging
//! stations were added on purpose as an extension) and lack some it lists
//! (`fixture_tests.rs` `missing_poi` names them). Because
//! [`would_match_poi`] also removes an element from `addresses`, every
//! value here decides where an address lands as well as whether a POI is
//! drawn.

use super::attrs::{
    Attr, BoolKey, IntKey, StrKey, attr_bool, attr_dyn, attr_int, attr_str, name_attrs,
};
use super::osm_value;
use super::tags::Tags;
use super::types::{Hits, Layer, LayerMatch, OsmGeomType};
use smallvec::{SmallVec, smallvec};

// ---------------------------------------------------------------------------
// Entry points (called from shortbread dispatch)
// ---------------------------------------------------------------------------

/// Returns true if the tags would match a POI (used by address layer to exclude POI elements).
/// Uses the same matching logic as `pois_match` - only specific values are considered POIs,
/// not bare key presence. It builds and discards the category attributes; a
/// separate predicate would be a second copy of every rule below, kept in
/// step by hand, to save an allocation on the rare element that has a POI
/// key at all.
pub(crate) fn would_match_poi(tags: &Tags<'_>) -> bool {
    pois_match(tags).is_some()
}

pub(super) fn match_pois(tags: &Tags<'_>, geom: OsmGeomType, out: &mut Hits) {
    if let Some(mut attrs) = pois_match(tags) {
        attrs.extend(pois_common_attrs(tags));
        out.push(LayerMatch {
            layer: Layer::Pois,
            min_zoom: Layer::Pois.min_zoom(),
            geom_expect: Layer::Pois.point_geom_expect(geom),
            paint_rank: 0,
            attrs,
        });
    }
}

// ---------------------------------------------------------------------------
// Common attrs
// ---------------------------------------------------------------------------

fn pois_common_attrs(tags: &Tags<'_>) -> SmallVec<[Attr; 8]> {
    let mut attrs = SmallVec::new();
    attrs.extend(name_attrs(tags));
    if let Some(v) = tags.get("addr:housename") {
        attrs.push(attr_dyn(StrKey::Housename, v));
    }
    if let Some(v) = tags.get("addr:housenumber") {
        attrs.push(attr_dyn(StrKey::Housenumber, v));
    }
    attrs
}

// ---------------------------------------------------------------------------
// Tag matching
// ---------------------------------------------------------------------------

/// Match POI tags. Returns the base attrs (the category key) if matched.
fn pois_match(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    if let Some(attrs) = pois_match_amenity(tags) {
        return Some(attrs);
    }
    if let Some(attrs) = pois_match_emergency(tags) {
        return Some(attrs);
    }
    if let Some(v) = tags.get("highway")
        && v == "emergency_access_point"
    {
        return Some(smallvec![attr_dyn(StrKey::Highway, v)]);
    }
    if let Some(attrs) = pois_match_historic(tags) {
        return Some(attrs);
    }
    if let Some(attrs) = pois_match_leisure(tags) {
        return Some(attrs);
    }
    if let Some(attrs) = pois_match_man_made(tags) {
        return Some(attrs);
    }
    if let Some(attrs) = pois_match_natural(tags) {
        return Some(attrs);
    }
    if tags.has_value("office", "diplomatic") {
        return Some(smallvec![attr_str(StrKey::Office, "diplomatic")]);
    }
    if let Some(attrs) = pois_match_shop(tags) {
        return Some(attrs);
    }
    if let Some(attrs) = pois_match_tourism(tags) {
        return Some(attrs);
    }
    None
}

#[allow(clippy::too_many_lines)]
fn pois_match_amenity(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    static AMENITY_VALUES: &[&str] = &[
        "arts_centre",
        "atm",
        "bank",
        "bar",
        "bench",
        "bicycle_parking",
        "bicycle_rental",
        "biergarten",
        "bus_station",
        "cafe",
        "car_sharing",
        "cinema",
        "clinic",
        "charging_station",
        "college",
        "community_centre",
        "courthouse",
        "dentist",
        "doctors",
        "drinking_water",
        "embassy",
        "fast_food",
        "fire_station",
        "fountain",
        "fuel",
        "hospital",
        "hunting_stand",
        "ice_cream",
        "kindergarten",
        "library",
        "marketplace",
        "nightclub",
        "nursing_home",
        "parking",
        "pharmacy",
        "place_of_worship",
        "police",
        "post_box",
        "post_office",
        "prison",
        "pub",
        "recycling",
        "restaurant",
        "school",
        "shelter",
        "swimming_pool",
        "taxi",
        "telephone",
        "theatre",
        "toilets",
        "townhall",
        "university",
        "vending_machine",
        "veterinary",
        "waste_basket",
    ];
    let v = tags.get("amenity")?;
    if !AMENITY_VALUES.contains(&v) {
        return None;
    }
    let mut attrs = smallvec![attr_dyn(StrKey::Amenity, v)];
    // Special attrs per amenity type
    poi_amenity_special_attrs(tags, v, &mut attrs);
    Some(attrs)
}

fn poi_amenity_special_attrs(tags: &Tags<'_>, amenity: &str, attrs: &mut SmallVec<[Attr; 8]>) {
    match amenity {
        "restaurant" | "fast_food" | "pub" | "bar" | "cafe" => {
            if let Some(v) = tags.get("cuisine") {
                attrs.push(attr_dyn(StrKey::Cuisine, v));
            }
        }
        "vending_machine" => {
            if let Some(v) = tags.get("vending") {
                attrs.push(attr_dyn(StrKey::Vending, v));
            }
        }
        "place_of_worship" => {
            if let Some(v) = tags.get("religion") {
                attrs.push(attr_dyn(StrKey::Religion, v));
            }
            if let Some(v) = tags.get("denomination") {
                attrs.push(attr_dyn(StrKey::Denomination, v));
            }
        }
        "recycling" => {
            poi_recycling_attrs(tags, attrs);
        }
        "bank" => {
            let has_atm = tags.has_value("atm", "yes");
            attrs.push(attr_bool(BoolKey::Atm, has_atm));
        }
        _ => {}
    }
}

fn poi_recycling_attrs(tags: &Tags<'_>, attrs: &mut SmallVec<[Attr; 8]>) {
    // Each attribute key is the OSM tag it reads.
    for key in [
        BoolKey::RecyclingGlassBottles,
        BoolKey::RecyclingPaper,
        BoolKey::RecyclingClothes,
        BoolKey::RecyclingScrapMetal,
    ] {
        attrs.push(attr_bool(key, tags.has_value(key.name(), "yes")));
    }
}

/// Match a tag key against an allowed values list. Returns attrs with the
/// matched value; the attribute key is the OSM tag it reads.
fn match_tag_in_list(
    tags: &Tags<'_>,
    key: StrKey,
    allowed: &[&str],
) -> Option<SmallVec<[Attr; 8]>> {
    let v = tags.get(key.name())?;
    if !allowed.contains(&v) {
        return None;
    }
    Some(smallvec![attr_dyn(key, v)])
}

fn pois_match_emergency(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    static VALUES: &[&str] = &[
        "defibrillator",
        "fire_hydrant",
        "phone",
        "fire_extinguisher",
        "fire_water_pond",
        "water_tank",
        "suction_point",
    ];
    match_tag_in_list(tags, StrKey::Emergency, VALUES)
}

fn pois_match_historic(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    static VALUES: &[&str] = &[
        "archaeological_site",
        "battlefield",
        "castle",
        "fort",
        "memorial",
        "monument",
        "ruins",
        "wayside_cross",
        "wayside_shrine",
    ];
    match_tag_in_list(tags, StrKey::Historic, VALUES)
}

fn pois_match_leisure(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    static LEISURE_VALUES: &[&str] = &[
        "dog_park",
        "golf_course",
        "ice_rink",
        "miniature_golf",
        "pitch",
        "playground",
        "sports_centre",
    ];
    let v = tags.get("leisure")?;
    if !LEISURE_VALUES.contains(&v) {
        return None;
    }
    let mut attrs = smallvec![attr_dyn(StrKey::Leisure, v)];
    // pitch and sports_centre get sport attr
    if (v == "pitch" || v == "sports_centre")
        && let Some(s) = tags.get("sport")
    {
        attrs.push(attr_dyn(StrKey::Sport, s));
    }
    Some(attrs)
}

fn pois_match_man_made(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    static MAN_MADE_VALUES: &[&str] = &[
        "lighthouse",
        "mast",
        "tower",
        "water_tower",
        "water_well",
        "windmill",
    ];
    let v = tags.get("man_made")?;
    if !MAN_MADE_VALUES.contains(&v) {
        return None;
    }
    let mut attrs = smallvec![attr_dyn(StrKey::ManMade, v)];
    if v == "tower"
        && let Some(tt) = tags.get("tower:type")
    {
        attrs.push(attr_dyn(StrKey::TowerType, tt));
    }
    Some(attrs)
}

fn parse_ele_meters(raw: &str) -> Option<i64> {
    let rounded = osm_value::parse_length_m(raw)?.round();
    if !rounded.is_finite() {
        return None;
    }
    // Elevation is emitted as i64. Reject values the attribute cannot
    // represent instead of clamping them to an elevation OSM did not supply.
    const I64_LOWER_BOUND_INCLUSIVE: f64 = -9_223_372_036_854_775_808.0;
    const I64_UPPER_BOUND_EXCLUSIVE: f64 = 9_223_372_036_854_775_808.0;
    if rounded < I64_LOWER_BOUND_INCLUSIVE || rounded >= I64_UPPER_BOUND_EXCLUSIVE {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    {
        Some(rounded as i64)
    }
}

fn pois_match_natural(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    if let Some(v) = tags.get("natural")
        && (v == "peak" || v == "volcano")
    {
        let mut attrs = smallvec![attr_dyn(StrKey::Natural, v)];
        if let Some(ele) = tags.get("ele")
            && let Some(meters) = parse_ele_meters(ele)
        {
            attrs.push(attr_int(IntKey::Ele, meters));
        }
        return Some(attrs);
    }
    if tags.has_value("mountain_pass", "yes") {
        let mut attrs = smallvec![attr_str(StrKey::Natural, "pass")];
        if let Some(ele) = tags.get("ele")
            && let Some(meters) = parse_ele_meters(ele)
        {
            attrs.push(attr_int(IntKey::Ele, meters));
        }
        return Some(attrs);
    }
    None
}

fn pois_match_shop(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    static VALUES: &[&str] = &[
        "alcohol",
        "bakery",
        "beauty",
        "beverages",
        "bicycle",
        "books",
        "butcher",
        "car",
        "car_parts",
        "car_repair",
        "chemist",
        "clothes",
        "computer",
        "confectionery",
        "convenience",
        "department_store",
        "doityourself",
        "electronics",
        "florist",
        "furniture",
        "garden_centre",
        "gift",
        "greengrocer",
        "hairdresser",
        "hardware",
        "jewelry",
        "kiosk",
        "laundry",
        "mall",
        "mobile_phone",
        "optician",
        "outdoor",
        "pet",
        "shoes",
        "sports",
        "stationery",
        "supermarket",
        "toys",
    ];
    match_tag_in_list(tags, StrKey::Shop, VALUES)
}

fn pois_match_tourism(tags: &Tags<'_>) -> Option<SmallVec<[Attr; 8]>> {
    static TOURISM_VALUES: &[&str] = &[
        "alpine_hut",
        "artwork",
        "attraction",
        "camp_site",
        "caravan_site",
        "gallery",
        "guest_house",
        "hostel",
        "hotel",
        "information",
        "motel",
        "museum",
        "picnic_site",
        "viewpoint",
    ];
    let v = tags.get("tourism")?;
    if !TOURISM_VALUES.contains(&v) {
        return None;
    }
    let mut attrs = smallvec![attr_dyn(StrKey::Tourism, v)];
    if v == "information"
        && let Some(i) = tags.get("information")
    {
        attrs.push(attr_dyn(StrKey::Information, i));
    }
    Some(attrs)
}

#[cfg(test)]
mod tests {
    use super::super::match_element;
    use super::super::types::GeomExpect;
    use super::*;

    #[test]
    fn poi_dispatch_preserves_geometry_and_attribute_order() {
        let tags = Tags(&[("name", "School"), ("amenity", "school")]);
        for (geom, expected) in [
            (OsmGeomType::Node, GeomExpect::Point),
            (OsmGeomType::ClosedWay, GeomExpect::PolygonPointOnSurface),
        ] {
            let matches = match_element(&tags, geom, None).into_provisional();
            let poi = matches
                .iter()
                .find(|matched| matched.layer == Layer::Pois)
                .expect("school matches the POI layer");
            assert_eq!(poi.min_zoom, 14);
            assert_eq!(poi.geom_expect, expected);
            let attrs: Vec<_> = poi
                .attrs
                .iter()
                .map(|attr| (attr.key().name(), attr.value().as_str()))
                .collect();
            assert_eq!(
                attrs,
                [("amenity", Some("school")), ("name", Some("School"))]
            );
        }
    }
}
