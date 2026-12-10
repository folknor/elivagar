// Land coverage layers: land, sites, buildings, addresses.

use super::attrs::{IntKey, StrKey, attr_dyn, attr_int, attr_kind};
use super::matcher::{KindRow, kind_rows};
use super::tags::{Tags, k};
use super::types::{GeomExpect, Hits, Layer, LayerMatch, OsmGeomType, RankAttributes, RankError};
use smallvec::{SmallVec, smallvec};

// ---------------------------------------------------------------------------
// Land
// ---------------------------------------------------------------------------

wire_kinds! {
    /// Every `kind` value the land layer emits. Each kind owns its wire name, its
    /// zoom floor and its paint rank, so the matcher, the verifier and the
    /// interning dictionary read one vocabulary. Zoom is a property of the output
    /// kind in this profile: the one kind reached from two tags (`forest`, from
    /// `landuse=forest` and `natural=wood`) has the same floor through both.
    pub enum LandKind {
        Residential = "residential",
        Commercial = "commercial",
        Retail = "retail",
        Industrial = "industrial",
        Garages = "garages",
        Railway = "railway",
        Brownfield = "brownfield",
        Greenfield = "greenfield",
        Landfill = "landfill",
        Quarry = "quarry",
        Farmyard = "farmyard",
        Farmland = "farmland",
        Meadow = "meadow",
        Orchard = "orchard",
        Vineyard = "vineyard",
        Allotments = "allotments",
        PlantNursery = "plant_nursery",
        GreenhouseHorticulture = "greenhouse_horticulture",
        Park = "park",
        GolfCourse = "golf_course",
        RecreationGround = "recreation_ground",
        VillageGreen = "village_green",
        Cemetery = "cemetery",
        GraveYard = "grave_yard",
        BareRock = "bare_rock",
        Scree = "scree",
        Shingle = "shingle",
        Sand = "sand",
        Beach = "beach",
        Grassland = "grassland",
        Heath = "heath",
        Scrub = "scrub",
        Bog = "bog",
        Marsh = "marsh",
        StringBog = "string_bog",
        Swamp = "swamp",
        WetMeadow = "wet_meadow",
        Grass = "grass",
        Garden = "garden",
        Playground = "playground",
        MiniatureGolf = "miniature_golf",
        Forest = "forest",
    }
}

impl LandKind {
    /// The kind whose wire name is `name`, if the land layer emits it.
    pub fn from_name(name: &str) -> Option<LandKind> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// The lowest zoom the kind is emitted at: Shortbread 1.0's default of
    /// 11 and its overrides of 7, 10 and 13.
    pub const fn min_zoom(self) -> u8 {
        use LandKind::*;
        match self {
            Forest => 7,
            Residential | Commercial | Retail | Industrial | Garages | Railway | Brownfield
            | Greenfield | Landfill | Farmyard | Farmland | Sand | Beach => 10,
            Quarry
            | Meadow
            | Orchard
            | Vineyard
            | Allotments
            | PlantNursery
            | GreenhouseHorticulture
            | RecreationGround
            | VillageGreen
            | Park
            | GolfCourse
            | Garden
            | Playground
            | MiniatureGolf
            | Grass
            | BareRock
            | Scree
            | Shingle
            | Grassland
            | Heath
            | Scrub
            | Bog
            | Marsh
            | StringBog
            | Swamp
            | WetMeadow => 11,
            Cemetery | GraveYard => 13,
        }
    }

    /// Within-layer paint rank, in six background-first bands: smaller
    /// ranks are emitted first and so painted below.
    pub const fn paint_rank(self) -> u8 {
        use LandKind::*;
        match self {
            Residential | Commercial | Retail | Industrial | Garages | Railway | Brownfield
            | Greenfield | Landfill | Quarry | Farmyard => 0,
            Farmland
            | Meadow
            | Orchard
            | Vineyard
            | Allotments
            | PlantNursery
            | GreenhouseHorticulture => 1,
            Park | GolfCourse | RecreationGround | VillageGreen | Cemetery | GraveYard => 2,
            BareRock | Scree | Shingle | Sand | Beach | Grassland | Heath | Scrub | Bog | Marsh
            | StringBog | Swamp | WetMeadow => 3,
            Grass | Garden | Playground | MiniatureGolf => 4,
            Forest => 5,
        }
    }
}

fn land_layer_match<'a>(kind: LandKind, geom_expect: GeomExpect) -> LayerMatch<'a> {
    LayerMatch {
        layer: Layer::Land,
        min_zoom: kind.min_zoom(),
        geom_expect,
        paint_rank: u16::from(kind.paint_rank()),
        attrs: smallvec![attr_kind(kind)],
    }
}

/// Polygons only. Shortbread has no line feature in `land`; a `natural=cliff`
/// line this profile once added was an undocumented extension, removed so the
/// default output is plain Shortbread.
pub(super) fn match_land<'a>(tags: &Tags<'a>, geom: OsmGeomType, out: &mut Hits<'a>) {
    if matches!(geom, OsmGeomType::ClosedWay | OsmGeomType::MultiPolygon)
        && let Some(kind) = land_match(tags)
    {
        out.push(land_layer_match(kind, GeomExpect::Polygon));
    }
}

pub(super) fn recover_paint_rank(attrs: &RankAttributes<'_>) -> Result<u8, RankError> {
    let kind = LandKind::from_name(attrs.kind).ok_or(RankError::UnknownLandKind)?;
    Ok(kind.paint_rank())
}

/// Tag precedence: amenity, landuse, leisure, natural, then wetland. The
/// first key carrying a listed value wins.
fn land_match(tags: &Tags<'_>) -> Option<LandKind> {
    if let Some(v) = tags.get(k!("amenity"))
        && v == "grave_yard"
    {
        return Some(LandKind::GraveYard);
    }
    if let Some(v) = tags.get(k!("landuse"))
        && let r @ Some(_) = land_match_landuse(v)
    {
        return r;
    }
    if let Some(v) = tags.get(k!("leisure"))
        && let r @ Some(_) = land_match_leisure(v)
    {
        return r;
    }
    if let Some(v) = tags.get(k!("natural"))
        && let r @ Some(_) = land_match_natural(v)
    {
        return r;
    }
    if let Some(v) = tags.get(k!("wetland")) {
        return land_match_wetland(v);
    }
    None
}

fn land_match_landuse(v: &str) -> Option<LandKind> {
    use LandKind::*;
    Some(match v {
        "forest" => Forest,
        "farmland" => Farmland,
        "farmyard" => Farmyard,
        "meadow" => Meadow,
        "orchard" => Orchard,
        "vineyard" => Vineyard,
        "allotments" => Allotments,
        "brownfield" => Brownfield,
        "cemetery" => Cemetery,
        "commercial" => Commercial,
        "garages" => Garages,
        "grass" => Grass,
        "greenfield" => Greenfield,
        "greenhouse_horticulture" => GreenhouseHorticulture,
        "industrial" => Industrial,
        "landfill" => Landfill,
        "plant_nursery" => PlantNursery,
        "quarry" => Quarry,
        "railway" => Railway,
        "recreation_ground" => RecreationGround,
        "residential" => Residential,
        "retail" => Retail,
        "village_green" => VillageGreen,
        _ => return None,
    })
}

fn land_match_leisure(v: &str) -> Option<LandKind> {
    use LandKind::*;
    Some(match v {
        "garden" => Garden,
        "golf_course" => GolfCourse,
        "miniature_golf" => MiniatureGolf,
        "park" => Park,
        "playground" => Playground,
        _ => return None,
    })
}

fn land_match_natural(v: &str) -> Option<LandKind> {
    use LandKind::*;
    Some(match v {
        "wood" => Forest,
        "bare_rock" => BareRock,
        "beach" => Beach,
        "grassland" => Grassland,
        "heath" => Heath,
        "sand" => Sand,
        "scree" => Scree,
        "scrub" => Scrub,
        "shingle" => Shingle,
        _ => return None,
    })
}

fn land_match_wetland(v: &str) -> Option<LandKind> {
    use LandKind::*;
    Some(match v {
        "bog" => Bog,
        "marsh" => Marsh,
        "string_bog" => StringBog,
        "swamp" => Swamp,
        "wet_meadow" => WetMeadow,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Sites
// ---------------------------------------------------------------------------

wire_kinds! {
    /// `kind` of sites.
    pub(super) enum SiteKind {
        DangerArea = "danger_area",
        SportsCentre = "sports_centre",
        Construction = "construction",
        BicycleParking = "bicycle_parking",
        College = "college",
        Hospital = "hospital",
        Parking = "parking",
        Prison = "prison",
        University = "university",
        School = "school",
    }
}

// Shortbread 1.0's sites table, kinds as published: the sports centre kind is
// `sports_centre`, the OSM spelling. The Planetiler sample schema in the test
// fixtures spells it `sports_center` and omits `school`; the published text
// wins.
pub(super) const SITES: &[KindRow] = kind_rows![
    ("military", "danger_area", SiteKind::DangerArea),
    ("leisure", "sports_centre", SiteKind::SportsCentre),
    ("landuse", "construction", SiteKind::Construction),
    ("amenity", "bicycle_parking", SiteKind::BicycleParking),
    ("amenity", "college", SiteKind::College),
    ("amenity", "hospital", SiteKind::Hospital),
    ("amenity", "parking", SiteKind::Parking),
    ("amenity", "prison", SiteKind::Prison),
    ("amenity", "university", SiteKind::University),
    ("amenity", "school", SiteKind::School),
];

// ---------------------------------------------------------------------------
// Buildings
// ---------------------------------------------------------------------------

/// Shortbread 1.0 gives a building one attribute, the constant `dummy=1`.
/// Heights and levels are not in the schema (the reference generators carry
/// them only behind an opt-in), so they are not emitted.
pub(super) fn match_buildings<'a>(tags: &Tags<'a>, _: super::Profile, out: &mut Hits<'a>) {
    if let Some(v) = tags.get(k!("building"))
        && v != "no"
    {
        out.push(LayerMatch {
            layer: Layer::Buildings,
            min_zoom: Layer::Buildings.min_zoom(),
            geom_expect: GeomExpect::Polygon,
            paint_rank: 0,
            attrs: smallvec![attr_int(IntKey::Dummy, 1)],
        });
    }
}

// ---------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------

/// Check if the element qualifies as a POI (excludes from address layer).
/// Uses specific value matching (via `pois::would_match_poi`) rather than bare
/// key presence, so that e.g. `office=company` does not suppress addresses.
/// Changes to the shared POI tag matcher also change address exclusions.
/// POI zoom and geometry restrictions live in separate dispatch paths. The
/// POI lists are the profile's, so addresses follow the version too.
fn is_poi_element(tags: &Tags<'_>, profile: super::Profile) -> bool {
    crate::pois::would_match_poi(tags, profile)
}

pub(super) fn match_addresses<'a>(
    tags: &Tags<'a>,
    geom: OsmGeomType,
    profile: super::Profile,
    out: &mut Hits<'a>,
) {
    if is_poi_element(tags, profile) {
        return;
    }
    let has_number = tags.has(k!("addr:housenumber"));
    let has_housename = tags.has(k!("addr:housename"));
    if !has_number && !has_housename {
        return;
    }
    let mut attrs = SmallVec::new();
    if let Some(v) = tags.get(k!("addr:housename")) {
        attrs.push(attr_dyn(StrKey::Housename, v));
    }
    if let Some(v) = tags.get(k!("addr:housenumber")) {
        attrs.push(attr_dyn(StrKey::Housenumber, v));
    }
    out.push(LayerMatch {
        layer: Layer::Addresses,
        min_zoom: Layer::Addresses.min_zoom(),
        geom_expect: Layer::Addresses.point_geom_expect(geom),
        paint_rank: 0,
        attrs,
    });
}

#[cfg(test)]
mod land_kind_tests {
    use super::LandKind;

    #[test]
    fn all_is_every_variant_in_order() {
        assert_eq!(LandKind::ALL.len(), LandKind::Forest as usize + 1);
        for (i, kind) in LandKind::ALL.into_iter().enumerate() {
            assert_eq!(kind as usize, i);
            assert_eq!(LandKind::from_name(kind.as_str()), Some(kind));
        }
    }

    /// Independent of the rank method: a wrong edit to the method fails here
    /// even though producer and verifier share it.
    #[test]
    fn ranks_and_zooms_match_independent_fixture() {
        let fixture = [
            ("residential", 0, 10),
            ("commercial", 0, 10),
            ("retail", 0, 10),
            ("industrial", 0, 10),
            ("garages", 0, 10),
            ("railway", 0, 10),
            ("brownfield", 0, 10),
            ("greenfield", 0, 10),
            ("landfill", 0, 10),
            ("quarry", 0, 11),
            ("farmyard", 0, 10),
            ("farmland", 1, 10),
            ("meadow", 1, 11),
            ("orchard", 1, 11),
            ("vineyard", 1, 11),
            ("allotments", 1, 11),
            ("plant_nursery", 1, 11),
            ("greenhouse_horticulture", 1, 11),
            ("park", 2, 11),
            ("golf_course", 2, 11),
            ("recreation_ground", 2, 11),
            ("village_green", 2, 11),
            ("cemetery", 2, 13),
            ("grave_yard", 2, 13),
            ("bare_rock", 3, 11),
            ("scree", 3, 11),
            ("shingle", 3, 11),
            ("sand", 3, 10),
            ("beach", 3, 10),
            ("grassland", 3, 11),
            ("heath", 3, 11),
            ("scrub", 3, 11),
            ("bog", 3, 11),
            ("marsh", 3, 11),
            ("string_bog", 3, 11),
            ("swamp", 3, 11),
            ("wet_meadow", 3, 11),
            ("grass", 4, 11),
            ("garden", 4, 11),
            ("playground", 4, 11),
            ("miniature_golf", 4, 11),
            ("forest", 5, 7),
        ];
        assert_eq!(fixture.len(), LandKind::ALL.len());
        for (name, rank, zoom) in fixture {
            let kind = LandKind::from_name(name).expect("fixture kind is a LandKind");
            assert_eq!(kind.paint_rank(), rank, "{name}");
            assert_eq!(kind.min_zoom(), zoom, "{name}");
        }
    }

    #[test]
    fn land_bands_background_first() {
        use LandKind::*;
        let bands = [Residential, Farmland, Park, Sand, Grass, Forest];
        for pair in bands.windows(2) {
            assert!(pair[0].paint_rank() < pair[1].paint_rank());
        }
    }

    /// corpus/style.toml is read by brokkr's canonical renderer; a land kind
    /// without a match row renders in the background color and reads as
    /// missing, so every `LandKind` must have one.
    #[test]
    fn corpus_style_styles_every_land_kind() {
        let style = include_str!("../../../../corpus/style.toml");
        let land = style
            .split("[[layer]]")
            .find(|block| block.contains("name = \"land\""))
            .expect("style has a land layer");
        let styled: Vec<&str> = land
            .lines()
            .filter_map(|line| line.trim().strip_prefix("value = \""))
            .filter_map(|rest| rest.strip_suffix('"'))
            .collect();
        for kind in LandKind::ALL {
            assert!(
                styled.contains(&kind.as_str()),
                "corpus/style.toml has no land match for {:?}",
                kind.as_str()
            );
        }
    }
}
