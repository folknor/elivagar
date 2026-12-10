//! Point of interest tag matching for the Shortbread 1.0 schema.
//!
//! One decision, [`poi_categories`], reads every category key Shortbread 1.0
//! lists for `pois`. An element is a POI when any of them carries a listed
//! value, and each such key becomes its own attribute, so `amenity=cafe` with
//! `shop=bakery` carries both. The address layer asks the same decision
//! (through [`would_match_poi`]): Shortbread's `addresses` filter is the
//! negation of the `pois` filter, so every value here decides where an
//! address lands as well as whether a POI is drawn.
//!
//! The value lists are the published ones for each profile and nothing
//! else; the spec fixture test compares the 1.0 lists ([`CATEGORY_KEYS`])
//! with the vendored schema in both directions. 1.1 ([`CATEGORY_KEYS_1_1`])
//! adds `amenity=fuel` and `leisure=park` and moves `playground` and
//! `dog_park` from `amenity` to `leisure`. Values beyond the schema (peaks and passes with `ele`,
//! charging stations, the OpenMapTiles POI classes this profile once carried)
//! are deliberately absent: the reference generators emit plain Shortbread by
//! default, and an extension belongs behind an explicit, documented opt-in,
//! not in the default lists.
//!
//! Every key reads its first occurrence, as the other layers do: an element
//! tagged `office=company` then `office=diplomatic` is not a POI.

use super::Profile;
use super::attrs::{Attr, BoolKey, StrKey, attr_bool, attr_dyn, name_attrs};
use super::tags::{Key, Tags, k};
use super::types::{Hits, Layer, LayerMatch, OsmGeomType};
use smallvec::SmallVec;

// ---------------------------------------------------------------------------
// Entry points (called from shortbread dispatch)
// ---------------------------------------------------------------------------

/// Whether the tags make a POI, which excludes the element from the address
/// layer. Only listed values count, not bare key presence.
pub(crate) fn would_match_poi(tags: &Tags<'_>, profile: Profile) -> bool {
    category_keys(profile)
        .iter()
        .any(|&(_, key, values)| listed(tags, key, values).is_some())
}

pub(super) fn match_pois<'a>(
    tags: &Tags<'a>,
    geom: OsmGeomType,
    profile: Profile,
    out: &mut Hits<'a>,
) {
    let categories = poi_categories(tags, profile);
    if categories.iter().all(Option::is_none) {
        return;
    }
    out.push(LayerMatch {
        layer: Layer::Pois,
        min_zoom: Layer::Pois.min_zoom(),
        geom_expect: Layer::Pois.point_geom_expect(geom),
        paint_rank: 0,
        attrs: poi_attrs(&categories, tags, profile),
    });
}

// ---------------------------------------------------------------------------
// The category decision
// ---------------------------------------------------------------------------

type CategoryKeys = [(StrKey, Key, &'static [&'static str]); 9];

/// The category keys in the schema's attribute order, the key each reads and
/// the values Shortbread 1.0 lists for it.
pub(super) const CATEGORY_KEYS: CategoryKeys = [
    (StrKey::Amenity, k!("amenity"), AMENITY_VALUES),
    (StrKey::Leisure, k!("leisure"), LEISURE_VALUES),
    (StrKey::Tourism, k!("tourism"), TOURISM_VALUES),
    (StrKey::Shop, k!("shop"), SHOP_VALUES),
    (StrKey::ManMade, k!("man_made"), MAN_MADE_VALUES),
    (StrKey::Historic, k!("historic"), HISTORIC_VALUES),
    (StrKey::Emergency, k!("emergency"), EMERGENCY_VALUES),
    (StrKey::Highway, k!("highway"), HIGHWAY_VALUES),
    (StrKey::Office, k!("office"), OFFICE_VALUES),
];

/// [`CATEGORY_KEYS`] under Shortbread 1.1: only the amenity and leisure
/// lists differ.
pub(super) const CATEGORY_KEYS_1_1: CategoryKeys = [
    (StrKey::Amenity, k!("amenity"), AMENITY_VALUES_1_1),
    (StrKey::Leisure, k!("leisure"), LEISURE_VALUES_1_1),
    (StrKey::Tourism, k!("tourism"), TOURISM_VALUES),
    (StrKey::Shop, k!("shop"), SHOP_VALUES),
    (StrKey::ManMade, k!("man_made"), MAN_MADE_VALUES),
    (StrKey::Historic, k!("historic"), HISTORIC_VALUES),
    (StrKey::Emergency, k!("emergency"), EMERGENCY_VALUES),
    (StrKey::Highway, k!("highway"), HIGHWAY_VALUES),
    (StrKey::Office, k!("office"), OFFICE_VALUES),
];

const fn category_keys(profile: Profile) -> &'static CategoryKeys {
    match profile {
        Profile::Shortbread1_0 => &CATEGORY_KEYS,
        Profile::Shortbread1_1 => &CATEGORY_KEYS_1_1,
    }
}

const AMENITY: usize = 0;
const LEISURE: usize = 1;
const TOURISM: usize = 2;
const MAN_MADE: usize = 4;

type Categories<'a> = [Option<&'a str>; CATEGORY_KEYS.len()];

/// Each category key's listed value, by [`CATEGORY_KEYS`] position.
fn poi_categories<'a>(tags: &Tags<'a>, profile: Profile) -> Categories<'a> {
    category_keys(profile).map(|(_, key, values)| listed(tags, key, values))
}

/// The key's first value, if it is one of `allowed`.
fn listed<'a>(tags: &Tags<'a>, key: Key, allowed: &[&str]) -> Option<&'a str> {
    tags.get(key).filter(|v| allowed.contains(v))
}

/// The schema's attribute order: categories, names, address, then the
/// attributes a category value adds.
fn poi_attrs<'a>(
    categories: &Categories<'a>,
    tags: &Tags<'a>,
    profile: Profile,
) -> SmallVec<[Attr<'a>; 8]> {
    let mut attrs = SmallVec::new();
    for (&(attr_key, _, _), value) in CATEGORY_KEYS.iter().zip(categories) {
        if let Some(v) = value {
            attrs.push(attr_dyn(attr_key, v));
        }
    }
    attrs.extend(name_attrs(tags, profile));
    if let Some(v) = tags.get(k!("addr:housename")) {
        attrs.push(attr_dyn(StrKey::Housename, v));
    }
    if let Some(v) = tags.get(k!("addr:housenumber")) {
        attrs.push(attr_dyn(StrKey::Housenumber, v));
    }
    let amenity = categories[AMENITY];
    let leisure = categories[LEISURE];
    let mut copy = |key: StrKey, tag: Key| {
        if let Some(v) = tags.get(tag) {
            attrs.push(attr_dyn(key, v));
        }
    };
    if matches!(
        amenity,
        Some("restaurant" | "fast_food" | "pub" | "bar" | "cafe")
    ) {
        copy(StrKey::Cuisine, k!("cuisine"));
    }
    if matches!(leisure, Some("pitch" | "sports_centre")) {
        copy(StrKey::Sport, k!("sport"));
    }
    if amenity == Some("vending_machine") {
        copy(StrKey::Vending, k!("vending"));
    }
    if categories[TOURISM] == Some("information") {
        copy(StrKey::Information, k!("information"));
    }
    if categories[MAN_MADE] == Some("tower") {
        copy(StrKey::TowerType, k!("tower:type"));
    }
    if amenity == Some("place_of_worship") {
        copy(StrKey::Religion, k!("religion"));
        copy(StrKey::Denomination, k!("denomination"));
    }
    // The schema gives these booleans an explicit false, not an omission.
    if amenity == Some("recycling") {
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
    if amenity == Some("bank") {
        attrs.push(attr_bool(BoolKey::Atm, tags.has_value(k!("atm"), "yes")));
    }
    attrs
}

// ---------------------------------------------------------------------------
// Value lists (Shortbread 1.0, and the two 1.1 changes)
// ---------------------------------------------------------------------------

static AMENITY_VALUES: &[&str] = &[
    "arts_centre",
    "atm",
    "bank",
    "bar",
    "bench",
    "bicycle_rental",
    "biergarten",
    "cafe",
    "car_rental",
    "car_sharing",
    "car_wash",
    "cinema",
    "clinic",
    "college",
    "community_centre",
    "courthouse",
    "dentist",
    "doctors",
    "dog_park",
    "drinking_water",
    "embassy",
    "fast_food",
    "fire_station",
    "food_court",
    "fountain",
    "grave_yard",
    "hospital",
    "hunting_stand",
    "library",
    "marketplace",
    "nightclub",
    "nursing_home",
    "pharmacy",
    "place_of_worship",
    "playground",
    "police",
    "post_box",
    "post_office",
    "prison",
    "pub",
    "public_building",
    "recycling",
    "restaurant",
    "school",
    "shelter",
    "telephone",
    "theatre",
    "toilets",
    "townhall",
    "university",
    "vending_machine",
    "veterinary",
    "waste_basket",
];

static AMENITY_VALUES_1_1: &[&str] = &[
    "arts_centre",
    "atm",
    "bank",
    "bar",
    "bench",
    "bicycle_rental",
    "biergarten",
    "cafe",
    "car_rental",
    "car_sharing",
    "car_wash",
    "cinema",
    "clinic",
    "college",
    "community_centre",
    "courthouse",
    "dentist",
    "doctors",
    "drinking_water",
    "embassy",
    "fast_food",
    "fire_station",
    "food_court",
    "fountain",
    "fuel",
    "grave_yard",
    "hospital",
    "hunting_stand",
    "library",
    "marketplace",
    "nightclub",
    "nursing_home",
    "pharmacy",
    "place_of_worship",
    "police",
    "post_box",
    "post_office",
    "prison",
    "pub",
    "public_building",
    "recycling",
    "restaurant",
    "school",
    "shelter",
    "telephone",
    "theatre",
    "toilets",
    "townhall",
    "university",
    "vending_machine",
    "veterinary",
    "waste_basket",
];

static EMERGENCY_VALUES: &[&str] = &["defibrillator", "fire_hydrant", "phone"];

static HIGHWAY_VALUES: &[&str] = &["emergency_access_point"];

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
    "golf_course",
    "ice_rink",
    "pitch",
    "sports_centre",
    "stadium",
    "swimming_pool",
    "water_park",
];

static LEISURE_VALUES_1_1: &[&str] = &[
    "dog_park",
    "golf_course",
    "ice_rink",
    "park",
    "pitch",
    "playground",
    "sports_centre",
    "stadium",
    "swimming_pool",
    "water_park",
];

static MAN_MADE_VALUES: &[&str] = &[
    "lighthouse",
    "surveillance",
    "tower",
    "wastewater_plant",
    "water_well",
    "water_works",
    "watermill",
    "windmill",
];

static OFFICE_VALUES: &[&str] = &["diplomatic"];

static SHOP_VALUES: &[&str] = &[
    "alcohol",
    "bakery",
    "beauty",
    "beverages",
    "bicycle",
    "books",
    "butcher",
    "car",
    "chemist",
    "clothes",
    "computer",
    "convenience",
    "department_store",
    "doityourself",
    "dry_cleaning",
    "florist",
    "furniture",
    "garden_centre",
    "general",
    "gift",
    "greengrocer",
    "hairdresser",
    "hardware",
    "jewelry",
    "kiosk",
    "laundry",
    "mall",
    "mobile_phone",
    "newsagent",
    "optician",
    "outdoor",
    "shoes",
    "sports",
    "stationery",
    "supermarket",
    "toys",
    "travel_agency",
    "video",
];

static TOURISM_VALUES: &[&str] = &[
    "alpine_hut",
    "artwork",
    "bed_and_breakfast",
    "camp_site",
    "caravan_site",
    "chalet",
    "guest_house",
    "hostel",
    "hotel",
    "information",
    "motel",
    "picnic_site",
    "theme_park",
    "viewpoint",
    "zoo",
];

#[cfg(test)]
mod tests {
    use super::super::attrs::AttrValue;
    use super::super::match_element;
    use super::super::types::GeomExpect;
    use super::*;

    fn poi_attrs_of(pairs: &[(&str, &str)], geom: OsmGeomType) -> Option<Vec<(String, String)>> {
        let tags = Tags::new(pairs);
        let matches = match_element(&tags, geom, None, Profile::Shortbread1_0).into_provisional();
        let poi = matches.iter().find(|m| m.layer == Layer::Pois)?;
        Some(
            poi.attrs
                .iter()
                .map(|a| (a.key().name().to_owned(), format!("{:?}", a.value())))
                .collect(),
        )
    }

    fn has_address(pairs: &[(&str, &str)], geom: OsmGeomType) -> bool {
        let tags = Tags::new(pairs);
        match_element(&tags, geom, None, Profile::Shortbread1_0)
            .into_provisional()
            .iter()
            .any(|m| m.layer == Layer::Addresses)
    }

    #[test]
    fn poi_dispatch_preserves_geometry_and_attribute_order() {
        let tags = Tags::new(&[("name", "School"), ("amenity", "school")]);
        for (geom, expected) in [
            (OsmGeomType::Node, GeomExpect::Point),
            (OsmGeomType::ClosedWay, GeomExpect::PolygonPointOnSurface),
        ] {
            let matches =
                match_element(&tags, geom, None, Profile::Shortbread1_0).into_provisional();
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

    /// Every category key with a listed value is its own attribute, in the
    /// schema's order whatever the input order, with each key's extras.
    #[test]
    fn every_listed_category_is_emitted_in_schema_order() {
        let pairs = [
            ("addr:housenumber", "5"),
            ("addr:housename", "Hus"),
            ("name:de", "Ort"),
            ("name:en", "Place"),
            ("name", "Sted"),
            ("sport", "soccer"),
            ("cuisine", "coffee_shop"),
            ("office", "diplomatic"),
            ("highway", "emergency_access_point"),
            ("emergency", "phone"),
            ("historic", "ruins"),
            ("man_made", "tower"),
            ("tower:type", "communication"),
            ("shop", "bakery"),
            ("tourism", "information"),
            ("information", "board"),
            ("leisure", "pitch"),
            ("amenity", "cafe"),
        ];
        for geom in [
            OsmGeomType::Node,
            OsmGeomType::ClosedWay,
            OsmGeomType::MultiPolygon,
        ] {
            let attrs = poi_attrs_of(&pairs, geom).expect("a POI");
            let got: Vec<_> = attrs
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let expected: Vec<(&str, String)> = [
                ("amenity", "cafe"),
                ("leisure", "pitch"),
                ("tourism", "information"),
                ("shop", "bakery"),
                ("man_made", "tower"),
                ("historic", "ruins"),
                ("emergency", "phone"),
                ("highway", "emergency_access_point"),
                ("office", "diplomatic"),
                ("name", "Sted"),
                ("name_en", "Place"),
                ("name_de", "Ort"),
                ("housename", "Hus"),
                ("housenumber", "5"),
                ("cuisine", "coffee_shop"),
                ("sport", "soccer"),
                ("information", "board"),
                ("tower:type", "communication"),
            ]
            .into_iter()
            .map(|(k, v)| (k, format!("{:?}", AttrValue::Str(v.into()))))
            .collect();
            let expected: Vec<_> = expected.iter().map(|(k, v)| (*k, v.as_str())).collect();
            assert_eq!(got, expected, "{geom:?}");
        }
    }

    /// A key whose value is not listed adds no attribute and does not make
    /// the element a POI; one listed key does, and removes the address.
    #[test]
    fn unlisted_values_neither_emit_nor_exclude_addresses() {
        let node = OsmGeomType::Node;
        let mixed = [
            ("amenity", "cafe"),
            ("shop", "car_parts"),
            ("addr:housenumber", "1"),
        ];
        let attrs = poi_attrs_of(&mixed, node).expect("cafe is a POI");
        assert!(attrs.iter().all(|(k, _)| k != "shop"));
        assert!(!has_address(&mixed, node));

        for (key, value) in [
            ("amenity", "charging_station"),
            ("amenity", "parking"),
            ("amenity", "fuel"),
            ("leisure", "playground"),
            ("leisure", "park"),
            ("natural", "peak"),
            ("mountain_pass", "yes"),
            ("man_made", "mast"),
            ("shop", "electronics"),
            ("tourism", "museum"),
            ("emergency", "suction_point"),
        ] {
            for addr in [("addr:housenumber", "7"), ("addr:housename", "Haus")] {
                let pairs = [(key, value), addr];
                for geom in [
                    OsmGeomType::Node,
                    OsmGeomType::ClosedWay,
                    OsmGeomType::MultiPolygon,
                ] {
                    assert!(poi_attrs_of(&pairs, geom).is_none(), "{key}={value}");
                    assert!(has_address(&pairs, geom), "{key}={value} {geom:?}");
                }
            }
        }
    }

    #[test]
    fn playground_and_dog_park_are_amenities_in_1_0() {
        for value in ["playground", "dog_park"] {
            let attrs =
                poi_attrs_of(&[("amenity", value)], OsmGeomType::Node).expect("listed amenity");
            assert_eq!(attrs[0].0, "amenity");
        }
    }

    /// Each key reads its first occurrence, `office` included.
    #[test]
    fn duplicate_keys_read_the_first_occurrence() {
        let node = OsmGeomType::Node;
        assert!(poi_attrs_of(&[("office", "diplomatic"), ("office", "company")], node).is_some());
        let later = [
            ("office", "company"),
            ("office", "diplomatic"),
            ("addr:housenumber", "3"),
        ];
        assert!(poi_attrs_of(&later, node).is_none());
        assert!(has_address(&later, node));
    }

    /// The booleans are present with an explicit false on their own
    /// category, and absent on any other.
    #[test]
    fn conditional_booleans_are_explicit_false_and_scoped() {
        let node = OsmGeomType::Node;
        let bank = poi_attrs_of(&[("amenity", "bank")], node).expect("bank");
        assert!(bank.contains(&("atm".to_owned(), "Bool(false)".to_owned())));
        assert!(bank.iter().all(|(k, _)| !k.starts_with("recycling:")));
        let recycling = poi_attrs_of(
            &[
                ("amenity", "recycling"),
                ("recycling:paper", "yes"),
                ("atm", "yes"),
            ],
            node,
        )
        .expect("recycling");
        assert!(recycling.contains(&("recycling:paper".to_owned(), "Bool(true)".to_owned())));
        assert!(recycling.contains(&("recycling:clothes".to_owned(), "Bool(false)".to_owned())));
        assert!(recycling.iter().all(|(k, _)| k != "atm"));
    }
}
