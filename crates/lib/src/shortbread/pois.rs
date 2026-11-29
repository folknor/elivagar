//! Point of interest tag matching for the Shortbread schema.
//!
//! One decision, [`poi_category`], says whether an element is a POI and of
//! which category; the POI layer builds its attributes from that category,
//! and the address layer asks the same decision (through
//! [`would_match_poi`]) without building any. Value lists are searched with
//! linear `.contains()` after the element's key is found.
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
use super::tags::{Key, Tags, k};
use super::types::{Hits, Layer, LayerMatch, OsmGeomType};
use smallvec::{SmallVec, smallvec};

// ---------------------------------------------------------------------------
// Entry points (called from shortbread dispatch)
// ---------------------------------------------------------------------------

/// Whether the tags make a POI, which excludes the element from the address
/// layer. Only listed values count, not bare key presence.
pub(crate) fn would_match_poi(tags: &Tags<'_>) -> bool {
    poi_category(tags).is_some()
}

pub(super) fn match_pois<'a>(tags: &Tags<'a>, geom: OsmGeomType, out: &mut Hits<'a>) {
    if let Some(category) = poi_category(tags) {
        let mut attrs = category_attrs(category, tags);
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

fn pois_common_attrs<'a>(tags: &Tags<'a>) -> SmallVec<[Attr<'a>; 8]> {
    let mut attrs = SmallVec::new();
    attrs.extend(name_attrs(tags));
    if let Some(v) = tags.get(k!("addr:housename")) {
        attrs.push(attr_dyn(StrKey::Housename, v));
    }
    if let Some(v) = tags.get(k!("addr:housenumber")) {
        attrs.push(attr_dyn(StrKey::Housenumber, v));
    }
    attrs
}

// ---------------------------------------------------------------------------
// The category decision
// ---------------------------------------------------------------------------

/// What made an element a POI, carrying the matched tag value.
#[derive(Clone, Copy)]
enum PoiCategory<'a> {
    Amenity(&'a str),
    Emergency(&'a str),
    EmergencyAccessPoint(&'a str),
    Historic(&'a str),
    Leisure(&'a str),
    ManMade(&'a str),
    /// `natural` peak or volcano.
    Natural(&'a str),
    /// `mountain_pass=yes`.
    Pass,
    /// `office=diplomatic`.
    Diplomatic,
    Shop(&'a str),
    Tourism(&'a str),
}

/// The first category in priority order. Listed keys read their first
/// occurrence; `mountain_pass=yes` and `office=diplomatic` match any.
fn poi_category<'a>(tags: &Tags<'a>) -> Option<PoiCategory<'a>> {
    use PoiCategory::*;
    if let Some(v) = listed(tags, k!("amenity"), AMENITY_VALUES) {
        return Some(Amenity(v));
    }
    if let Some(v) = listed(tags, k!("emergency"), EMERGENCY_VALUES) {
        return Some(Emergency(v));
    }
    if let Some(v) = tags.get(k!("highway"))
        && v == "emergency_access_point"
    {
        return Some(EmergencyAccessPoint(v));
    }
    if let Some(v) = listed(tags, k!("historic"), HISTORIC_VALUES) {
        return Some(Historic(v));
    }
    if let Some(v) = listed(tags, k!("leisure"), LEISURE_VALUES) {
        return Some(Leisure(v));
    }
    if let Some(v) = listed(tags, k!("man_made"), MAN_MADE_VALUES) {
        return Some(ManMade(v));
    }
    if let Some(v) = tags.get(k!("natural"))
        && (v == "peak" || v == "volcano")
    {
        return Some(Natural(v));
    }
    if tags.has_value(k!("mountain_pass"), "yes") {
        return Some(Pass);
    }
    if tags.has_value(k!("office"), "diplomatic") {
        return Some(Diplomatic);
    }
    if let Some(v) = listed(tags, k!("shop"), SHOP_VALUES) {
        return Some(Shop(v));
    }
    if let Some(v) = listed(tags, k!("tourism"), TOURISM_VALUES) {
        return Some(Tourism(v));
    }
    None
}

/// The key's first value, if it is one of `allowed`.
fn listed<'a>(tags: &Tags<'a>, key: Key, allowed: &[&str]) -> Option<&'a str> {
    tags.get(key).filter(|v| allowed.contains(v))
}

/// The category attribute, then the attributes the category adds.
fn category_attrs<'a>(category: PoiCategory<'a>, tags: &Tags<'a>) -> SmallVec<[Attr<'a>; 8]> {
    match category {
        PoiCategory::Amenity(v) => {
            let mut attrs = smallvec![attr_dyn(StrKey::Amenity, v)];
            poi_amenity_special_attrs(tags, v, &mut attrs);
            attrs
        }
        PoiCategory::Emergency(v) => smallvec![attr_dyn(StrKey::Emergency, v)],
        PoiCategory::EmergencyAccessPoint(v) => smallvec![attr_dyn(StrKey::Highway, v)],
        PoiCategory::Historic(v) => smallvec![attr_dyn(StrKey::Historic, v)],
        PoiCategory::Leisure(v) => {
            let mut attrs = smallvec![attr_dyn(StrKey::Leisure, v)];
            // pitch and sports_centre get sport attr
            if (v == "pitch" || v == "sports_centre")
                && let Some(s) = tags.get(k!("sport"))
            {
                attrs.push(attr_dyn(StrKey::Sport, s));
            }
            attrs
        }
        PoiCategory::ManMade(v) => {
            let mut attrs = smallvec![attr_dyn(StrKey::ManMade, v)];
            if v == "tower"
                && let Some(tt) = tags.get(k!("tower:type"))
            {
                attrs.push(attr_dyn(StrKey::TowerType, tt));
            }
            attrs
        }
        PoiCategory::Natural(v) => with_ele(attr_dyn(StrKey::Natural, v), tags),
        PoiCategory::Pass => with_ele(attr_str(StrKey::Natural, "pass"), tags),
        PoiCategory::Diplomatic => smallvec![attr_str(StrKey::Office, "diplomatic")],
        PoiCategory::Shop(v) => smallvec![attr_dyn(StrKey::Shop, v)],
        PoiCategory::Tourism(v) => {
            let mut attrs = smallvec![attr_dyn(StrKey::Tourism, v)];
            if v == "information"
                && let Some(i) = tags.get(k!("information"))
            {
                attrs.push(attr_dyn(StrKey::Information, i));
            }
            attrs
        }
    }
}

fn with_ele<'a>(natural: Attr<'a>, tags: &Tags<'a>) -> SmallVec<[Attr<'a>; 8]> {
    let mut attrs = smallvec![natural];
    if let Some(ele) = tags.get(k!("ele"))
        && let Some(meters) = parse_ele_meters(ele)
    {
        attrs.push(attr_int(IntKey::Ele, meters));
    }
    attrs
}

fn poi_amenity_special_attrs<'a>(
    tags: &Tags<'a>,
    amenity: &str,
    attrs: &mut SmallVec<[Attr<'a>; 8]>,
) {
    match amenity {
        "restaurant" | "fast_food" | "pub" | "bar" | "cafe" => {
            if let Some(v) = tags.get(k!("cuisine")) {
                attrs.push(attr_dyn(StrKey::Cuisine, v));
            }
        }
        "vending_machine" => {
            if let Some(v) = tags.get(k!("vending")) {
                attrs.push(attr_dyn(StrKey::Vending, v));
            }
        }
        "place_of_worship" => {
            if let Some(v) = tags.get(k!("religion")) {
                attrs.push(attr_dyn(StrKey::Religion, v));
            }
            if let Some(v) = tags.get(k!("denomination")) {
                attrs.push(attr_dyn(StrKey::Denomination, v));
            }
        }
        "recycling" => {
            poi_recycling_attrs(tags, attrs);
        }
        "bank" => {
            let has_atm = tags.has_value(k!("atm"), "yes");
            attrs.push(attr_bool(BoolKey::Atm, has_atm));
        }
        _ => {}
    }
}

fn poi_recycling_attrs(tags: &Tags<'_>, attrs: &mut SmallVec<[Attr; 8]>) {
    // Each attribute key is named after the OSM tag it reads.
    for (key, tag) in [
        (
            BoolKey::RecyclingGlassBottles,
            k!("recycling:glass_bottles"),
        ),
        (BoolKey::RecyclingPaper, k!("recycling:paper")),
        (BoolKey::RecyclingClothes, k!("recycling:clothes")),
        (BoolKey::RecyclingScrapMetal, k!("recycling:scrap_metal")),
    ] {
        attrs.push(attr_bool(key, tags.has_value(tag, "yes")));
    }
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

// ---------------------------------------------------------------------------
// Value lists
// ---------------------------------------------------------------------------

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

static EMERGENCY_VALUES: &[&str] = &[
    "defibrillator",
    "fire_hydrant",
    "phone",
    "fire_extinguisher",
    "fire_water_pond",
    "water_tank",
    "suction_point",
];

static HISTORIC_VALUES: &[&str] = &[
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

static LEISURE_VALUES: &[&str] = &[
    "dog_park",
    "golf_course",
    "ice_rink",
    "miniature_golf",
    "pitch",
    "playground",
    "sports_centre",
];

static MAN_MADE_VALUES: &[&str] = &[
    "lighthouse",
    "mast",
    "tower",
    "water_tower",
    "water_well",
    "windmill",
];

static SHOP_VALUES: &[&str] = &[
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

#[cfg(test)]
mod tests {
    use super::super::match_element;
    use super::super::types::GeomExpect;
    use super::*;

    #[test]
    fn poi_dispatch_preserves_geometry_and_attribute_order() {
        let tags = Tags::new(&[("name", "School"), ("amenity", "school")]);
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
