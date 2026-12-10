// Street infrastructure layers: streets, street_polygons, street_labels,
// street_labels_points, streets_polygons_labels, bridges.

use super::attrs::{
    Attr, AttrKey, BoolKey, IntKey, StrKey, attr_bool, attr_dyn, attr_int, attr_kind, attr_owned,
    name_attrs,
};
use super::matcher::{KindRow, first_tag_match, kind_rows};
use super::tags::{Key, Tags, k};
use super::types::{GeomExpect, Hits, Layer, LayerMatch};
use super::{has_name, is_bridge, is_tunnel, layer_tag};
use smallvec::{SmallVec, smallvec};

const STREET_FLAG_ATTRIBUTE_MIN_ZOOM: u8 = 11;

// ---------------------------------------------------------------------------
// Street kinds
// ---------------------------------------------------------------------------

wire_kinds! {
    /// The class of a street, rail or aeroway line: the `kind` value the streets
    /// and street_polygons layers emit. Declared in paint order, so the class
    /// rank is the discriminant. Street zoom floors are not a class property
    /// (street_labels uses its own floors and rail has a service override), so
    /// they stay in the matcher rows.
    pub enum StreetClass {
        Track = "track",
        Footway = "footway",
        Steps = "steps",
        Path = "path",
        Cycleway = "cycleway",
        Pedestrian = "pedestrian",
        LivingStreet = "living_street",
        Service = "service",
        Busway = "busway",
        BusGuideway = "bus_guideway",
        Taxiway = "taxiway",
        Runway = "runway",
        Unclassified = "unclassified",
        Residential = "residential",
        Tertiary = "tertiary",
        Secondary = "secondary",
        Primary = "primary",
        Trunk = "trunk",
        Motorway = "motorway",
        Funicular = "funicular",
        Monorail = "monorail",
        Tram = "tram",
        LightRail = "light_rail",
        Subway = "subway",
        NarrowGauge = "narrow_gauge",
        Rail = "rail",
    }
}

impl StreetClass {
    /// The class whose wire name is `name`, if the streets layers emit it.
    pub fn from_name(name: &str) -> Option<StreetClass> {
        Self::ALL.into_iter().find(|c| c.as_str() == name)
    }

    /// Whether the class comes from a `highway` row: neither a railway nor an
    /// aeroway. Only such a feature carries Shortbread 1.1's access
    /// attributes ("railways and aeroways do not have" them); a way tagged
    /// both is the identity its winning row gave it.
    pub const fn is_highway(self) -> bool {
        !self.is_rail() && !matches!(self, StreetClass::Runway | StreetClass::Taxiway)
    }

    /// Whether the class is a railway, which carries the `rail` attribute and
    /// no oneway attributes.
    pub const fn is_rail(self) -> bool {
        use StreetClass::*;
        matches!(
            self,
            Funicular | Monorail | Tram | LightRail | Subway | NarrowGauge | Rail
        )
    }

    /// Within-layer paint rank, the Shortbread street z-order "computed from
    /// road class, OSM layer=*, bridge=* and tunnel=* tags". Elevation-major,
    /// as the Shortbread authors' Tilemaker profile and Planetiler's imposm
    /// `wayzorder` both are: the elevation is the clamped OSM `layer` tag
    /// (`layer_tag`, -128..=127) plus one for a bridge or minus one for a
    /// tunnel, a bridge taking precedence when both are tagged (as in that
    /// profile), so a `layer=0` bridge ties a `layer=1` surface road and
    /// class decides. Within an elevation the class rank (the discriminant)
    /// orders, then a link sits below its parent. The elevation spans
    /// -129..=128, so the largest value is 257*52+25*2+1 = 13415.
    #[allow(clippy::cast_sign_loss)]
    pub const fn paint_rank(self, layer: i16, link: bool, tunnel: bool, bridge: bool) -> u16 {
        let layer = if layer < -128 {
            -128
        } else if layer > 127 {
            127
        } else {
            layer
        };
        let offset = if bridge {
            1
        } else if tunnel {
            -1
        } else {
            0
        };
        // layer is at least -128, so the elevation stratum is non-negative.
        let stratum = (layer + offset + 129) as u16;
        stratum * 52 + (self as u16) * 2 + if link { 0 } else { 1 }
    }
}

wire_kinds! {
    /// The five road classes that have `_link` variants. The wire name is
    /// the raw OSM value, which street_labels keeps as its `kind`.
    pub enum LinkClass {
        Motorway = "motorway_link",
        Trunk = "trunk_link",
        Primary = "primary_link",
        Secondary = "secondary_link",
        Tertiary = "tertiary_link",
    }
}

impl LinkClass {
    /// The parent class, which the streets layer emits as `kind`.
    pub const fn class(self) -> StreetClass {
        match self {
            LinkClass::Motorway => StreetClass::Motorway,
            LinkClass::Trunk => StreetClass::Trunk,
            LinkClass::Primary => StreetClass::Primary,
            LinkClass::Secondary => StreetClass::Secondary,
            LinkClass::Tertiary => StreetClass::Tertiary,
        }
    }
}

/// A street line as matched: a class, or a link road of one of the five
/// classes that have links. The streets layer splits a link into its parent
/// class plus `link=true`; street_labels keeps the raw `_link` name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreetKind {
    Road(StreetClass),
    Link(LinkClass),
}

impl StreetKind {
    pub const fn class(self) -> StreetClass {
        match self {
            StreetKind::Road(class) => class,
            StreetKind::Link(link) => link.class(),
        }
    }

    pub const fn is_link(self) -> bool {
        matches!(self, StreetKind::Link(_))
    }

    /// The `kind` attribute street_labels emits: the class, or the raw
    /// `_link` name.
    pub(crate) fn label_attr(self) -> Attr<'static> {
        match self {
            StreetKind::Road(class) => attr_kind(class),
            StreetKind::Link(link) => attr_kind(link),
        }
    }
}

// ---------------------------------------------------------------------------
// Streets (line)
// ---------------------------------------------------------------------------

/// Returns (kind, min_zoom) for the first listed match.
fn street_match(tags: &Tags<'_>) -> Option<(StreetKind, u8)> {
    use StreetClass as C;
    use StreetKind::{Link, Road};
    let (kind, mut zoom) = first_tag_match(
        tags,
        const {
            &[
                (Key::of("highway"), "motorway", (Road(C::Motorway), 5)),
                (Key::of("highway"), "trunk", (Road(C::Trunk), 6)),
                // Shortbread 1.0 lists "Motorways and their links" at 5+ and
                // "Trunk roads and their links" at 6+: every link class shares
                // its parent's zoom. The `link` attribute itself only appears
                // from z11, so below that a ramp reads as its parent road.
                (
                    Key::of("highway"),
                    "motorway_link",
                    (Link(LinkClass::Motorway), 5),
                ),
                (
                    Key::of("highway"),
                    "trunk_link",
                    (Link(LinkClass::Trunk), 6),
                ),
                (Key::of("highway"), "primary", (Road(C::Primary), 8)),
                (
                    Key::of("highway"),
                    "primary_link",
                    (Link(LinkClass::Primary), 8),
                ),
                (Key::of("highway"), "secondary", (Road(C::Secondary), 9)),
                (
                    Key::of("highway"),
                    "secondary_link",
                    (Link(LinkClass::Secondary), 9),
                ),
                (Key::of("highway"), "tertiary", (Road(C::Tertiary), 10)),
                (
                    Key::of("highway"),
                    "tertiary_link",
                    (Link(LinkClass::Tertiary), 10),
                ),
                (
                    Key::of("highway"),
                    "unclassified",
                    (Road(C::Unclassified), 12),
                ),
                (
                    Key::of("highway"),
                    "residential",
                    (Road(C::Residential), 12),
                ),
                (Key::of("highway"), "busway", (Road(C::Busway), 12)),
                (
                    Key::of("highway"),
                    "bus_guideway",
                    (Road(C::BusGuideway), 12),
                ),
                (
                    Key::of("highway"),
                    "living_street",
                    (Road(C::LivingStreet), 13),
                ),
                (Key::of("highway"), "service", (Road(C::Service), 13)),
                (Key::of("highway"), "pedestrian", (Road(C::Pedestrian), 13)),
                (Key::of("highway"), "track", (Road(C::Track), 13)),
                (Key::of("highway"), "footway", (Road(C::Footway), 13)),
                (Key::of("highway"), "steps", (Road(C::Steps), 13)),
                (Key::of("highway"), "path", (Road(C::Path), 13)),
                (Key::of("highway"), "cycleway", (Road(C::Cycleway), 13)),
                (Key::of("aeroway"), "runway", (Road(C::Runway), 11)),
                (Key::of("aeroway"), "taxiway", (Road(C::Taxiway), 13)),
                (Key::of("railway"), "rail", (Road(C::Rail), 10)),
                (
                    Key::of("railway"),
                    "narrow_gauge",
                    (Road(C::NarrowGauge), 10),
                ),
                (Key::of("railway"), "light_rail", (Road(C::LightRail), 10)),
                (Key::of("railway"), "subway", (Road(C::Subway), 10)),
                (Key::of("railway"), "tram", (Road(C::Tram), 10)),
                (Key::of("railway"), "funicular", (Road(C::Funicular), 10)),
                (Key::of("railway"), "monorail", (Road(C::Monorail), 10)),
            ]
        },
    )?;
    // Shortbread 1.0 for rail and narrow_gauge: "ways with service=* on
    // zoom level 10+, other ways on zoom level 8+". Mainline track, with
    // service missing or empty, starts at z8; sidings, yards and spurs keep
    // the table's z10. Planetiler's sample schema inverts this; the spec
    // text and the Shortbread authors' Tilemaker profile do not, and the
    // text is followed.
    if matches!(kind, Road(C::Rail | C::NarrowGauge))
        && tags.get(k!("service")).is_none_or(str::is_empty)
    {
        zoom = 8;
    }
    Some((kind, zoom))
}

pub(super) fn match_streets_line<'a>(tags: &Tags<'a>, profile: super::Profile, out: &mut Hits<'a>) {
    let (street, min_zoom) = match street_match(tags) {
        Some(v) => v,
        None => return,
    };
    let class = street.class();
    let is_link = street.is_link();
    let is_rail = class.is_rail();
    let tunnel = is_tunnel(tags);
    let bridge = is_bridge(tags);
    // kind: always emitted. Boolean attrs only when true (saves ~3-6 tags/feature).
    let mut attrs = smallvec![attr_kind(class)];
    if is_link {
        attrs.push(attr_bool(BoolKey::Link, true).visible_from(STREET_FLAG_ATTRIBUTE_MIN_ZOOM));
    }
    if is_rail {
        attrs.push(attr_bool(BoolKey::Rail, true));
    }
    if tunnel {
        attrs.push(attr_bool(BoolKey::Tunnel, true).visible_from(STREET_FLAG_ATTRIBUTE_MIN_ZOOM));
    }
    if bridge {
        attrs.push(attr_bool(BoolKey::Bridge, true).visible_from(STREET_FLAG_ATTRIBUTE_MIN_ZOOM));
    }
    // Oneway: only for non-railway, only when true
    if !is_rail {
        let oneway_val = tags.get(k!("oneway"));
        let is_oneway = matches!(
            oneway_val,
            Some("yes") | Some("1") | Some("true") | Some("-1")
        );
        let is_reverse = oneway_val == Some("-1");
        if is_oneway {
            attrs.push(attr_bool(BoolKey::Oneway, true).visible_from(14));
        }
        if is_reverse {
            attrs.push(attr_bool(BoolKey::OnewayReverse, true).visible_from(14));
        }
    }
    // Optional string attrs
    if let Some(v) = tags.get(k!("tracktype")) {
        attrs.push(attr_dyn(StrKey::Tracktype, v).visible_from(11));
    }
    if let Some(v) = tags.get(k!("surface")) {
        attrs.push(attr_dyn(StrKey::Surface, v).visible_from(11));
    }
    if let Some(v) = tags.get(k!("service")) {
        attrs.push(attr_dyn(StrKey::Service, v).visible_from(11));
    }
    if profile.is_1_1() {
        if class.is_highway() {
            for (key, chain) in ACCESS_CHAINS {
                if let Some(value) = chain
                    .iter()
                    .find_map(|&tag| tags.get(tag).and_then(access_class))
                {
                    attrs.push(attr_dyn(key, value).visible_from(ACCESS_MIN_ZOOM_1_1));
                }
            }
        }
    } else {
        if let Some(v) = tags.get(k!("bicycle")) {
            attrs.push(attr_dyn(StrKey::Bicycle, v).visible_from(14));
        }
        if let Some(v) = tags.get(k!("horse")) {
            attrs.push(attr_dyn(StrKey::Horse, v).visible_from(14));
        }
    }
    let paint_rank = class.paint_rank(layer_tag(tags.get(k!("layer"))), is_link, tunnel, bridge);
    out.push(LayerMatch {
        layer: Layer::Streets,
        min_zoom,
        geom_expect: GeomExpect::Line,
        paint_rank,
        attrs,
    });
}

/// The streets fields under Shortbread 1.1: 1.0's with the raw `bicycle`
/// and `horse` replaced by the four access attributes. The order is the
/// schema table's.
pub(super) const STREETS_FIELDS_1_1: &[AttrKey] = &[
    AttrKey::Kind,
    AttrKey::Link,
    AttrKey::Rail,
    AttrKey::Tunnel,
    AttrKey::Bridge,
    AttrKey::Oneway,
    AttrKey::OnewayReverse,
    AttrKey::Tracktype,
    AttrKey::Surface,
    AttrKey::Service,
    AttrKey::Motorcar,
    AttrKey::Bicycle,
    AttrKey::Foot,
    AttrKey::Horse,
];

/// Shortbread 1.1's access attributes appear from z13.
const ACCESS_MIN_ZOOM_1_1: u8 = 13;

/// Each 1.1 access attribute and the tags it reads, most specific first. The
/// first tag whose value maps (see [`access_class`]) decides; a tag whose
/// value does not map is skipped, as the text says ("other values are
/// removed and not considered").
const ACCESS_CHAINS: [(StrKey, &[Key]); 4] = [
    (
        StrKey::Motorcar,
        &[
            k!("motorcar"),
            k!("motor_vehicle"),
            k!("vehicle"),
            k!("access"),
        ],
    ),
    (
        StrKey::Bicycle,
        &[k!("bicycle"), k!("vehicle"), k!("access")],
    ),
    (StrKey::Foot, &[k!("foot"), k!("access")]),
    (StrKey::Horse, &[k!("horse"), k!("access")]),
];

/// The Shortbread 1.1 access mapping.
fn access_class(value: &str) -> Option<&'static str> {
    match value {
        "yes" | "designated" | "permissive" => Some("yes"),
        "customers" | "destination" | "agricultural" | "forestry" | "delivery" | "discouraged"
        | "permit" => Some("limited"),
        "dismount" | "military" | "private" | "no" => Some("no"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Street polygons
// ---------------------------------------------------------------------------

pub(super) fn match_street_polygons<'a>(tags: &Tags<'a>, _: super::Profile, out: &mut Hits<'a>) {
    if let Some((class, min_zoom)) = street_polygon_match(tags) {
        let mut attrs = smallvec![attr_kind(class)];
        let tunnel = is_tunnel(tags);
        let bridge = is_bridge(tags);
        if bridge {
            attrs.push(attr_bool(BoolKey::Bridge, true));
        }
        if tunnel {
            attrs.push(attr_bool(BoolKey::Tunnel, true));
        }
        if let Some(v) = tags.get(k!("service")) {
            attrs.push(attr_dyn(StrKey::Service, v));
        }
        if let Some(v) = tags.get(k!("surface")) {
            attrs.push(attr_dyn(StrKey::Surface, v));
        }
        let paint_rank = class.paint_rank(layer_tag(tags.get(k!("layer"))), false, tunnel, bridge);
        out.push(LayerMatch {
            layer: Layer::StreetPolygons,
            min_zoom,
            geom_expect: GeomExpect::Polygon,
            paint_rank,
            attrs,
        });
    }
}

fn street_polygon_match(tags: &Tags<'_>) -> Option<(StreetClass, u8)> {
    first_tag_match(
        tags,
        const {
            &[
                (Key::of("area:aeroway"), "runway", (StreetClass::Runway, 11)),
                (
                    Key::of("area:aeroway"),
                    "taxiway",
                    (StreetClass::Taxiway, 13),
                ),
                (
                    Key::of("highway"),
                    "pedestrian",
                    (StreetClass::Pedestrian, 14),
                ),
                (Key::of("highway"), "service", (StreetClass::Service, 14)),
            ]
        },
    )
}

// ---------------------------------------------------------------------------
// Street labels
// ---------------------------------------------------------------------------

pub(super) fn match_street_labels_line<'a>(
    tags: &Tags<'a>,
    profile: super::Profile,
    out: &mut Hits<'a>,
) {
    let has_ref = tags.has(k!("ref"));
    if !has_name(tags) && !has_ref {
        return;
    }
    let (kind, min_zoom) = match street_label_kind_and_zoom(tags) {
        Some(class) => class,
        None => return,
    };
    let mut attrs = smallvec![kind.label_attr()];
    attrs.extend(name_attrs(tags, profile));
    // ref: semicolons become newlines
    if let Some(r) = tags.get(k!("ref")) {
        let replaced = r.replace(';', "\n");
        let ref_rows = replaced.lines().count();
        let ref_cols = replaced
            .lines()
            .map(|s| s.chars().count())
            .max()
            .unwrap_or(0);
        attrs.push(attr_owned(StrKey::Ref, replaced));
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        {
            attrs.push(attr_int(IntKey::RefRows, ref_rows as i64));
            attrs.push(attr_int(IntKey::RefCols, ref_cols as i64));
        }
    }
    if is_tunnel(tags) {
        attrs.push(attr_bool(BoolKey::Tunnel, true));
    }
    out.push(LayerMatch {
        layer: Layer::StreetLabels,
        min_zoom,
        geom_expect: GeomExpect::Line,
        paint_rank: 0,
        attrs,
    });
}

fn street_label_kind_and_zoom(tags: &Tags<'_>) -> Option<(StreetKind, u8)> {
    use StreetClass as C;
    use StreetKind::{Link, Road};
    first_tag_match(
        tags,
        const {
            &[
                (Key::of("highway"), "motorway", (Road(C::Motorway), 10)),
                (Key::of("highway"), "trunk", (Road(C::Trunk), 12)),
                (Key::of("highway"), "primary", (Road(C::Primary), 12)),
                (Key::of("highway"), "secondary", (Road(C::Secondary), 13)),
                (Key::of("highway"), "tertiary", (Road(C::Tertiary), 13)),
                (
                    Key::of("highway"),
                    "motorway_link",
                    (Link(LinkClass::Motorway), 13),
                ),
                (
                    Key::of("highway"),
                    "trunk_link",
                    (Link(LinkClass::Trunk), 13),
                ),
                (
                    Key::of("highway"),
                    "primary_link",
                    (Link(LinkClass::Primary), 13),
                ),
                (
                    Key::of("highway"),
                    "secondary_link",
                    (Link(LinkClass::Secondary), 13),
                ),
                (
                    Key::of("highway"),
                    "tertiary_link",
                    (Link(LinkClass::Tertiary), 14),
                ),
                (
                    Key::of("highway"),
                    "unclassified",
                    (Road(C::Unclassified), 14),
                ),
                (
                    Key::of("highway"),
                    "residential",
                    (Road(C::Residential), 14),
                ),
                (Key::of("highway"), "busway", (Road(C::Busway), 14)),
                (
                    Key::of("highway"),
                    "bus_guideway",
                    (Road(C::BusGuideway), 14),
                ),
                (
                    Key::of("highway"),
                    "living_street",
                    (Road(C::LivingStreet), 14),
                ),
                (Key::of("highway"), "service", (Road(C::Service), 14)),
                (Key::of("highway"), "pedestrian", (Road(C::Pedestrian), 14)),
                (Key::of("highway"), "track", (Road(C::Track), 14)),
                (Key::of("highway"), "footway", (Road(C::Footway), 14)),
                (Key::of("highway"), "steps", (Road(C::Steps), 14)),
                (Key::of("highway"), "path", (Road(C::Path), 14)),
                (Key::of("highway"), "cycleway", (Road(C::Cycleway), 14)),
                (Key::of("aeroway"), "runway", (Road(C::Runway), 11)),
                (Key::of("aeroway"), "taxiway", (Road(C::Taxiway), 13)),
                (Key::of("railway"), "rail", (Road(C::Rail), 10)),
                (
                    Key::of("railway"),
                    "narrow_gauge",
                    (Road(C::NarrowGauge), 10),
                ),
                (Key::of("railway"), "light_rail", (Road(C::LightRail), 10)),
                (Key::of("railway"), "subway", (Road(C::Subway), 10)),
                (Key::of("railway"), "tram", (Road(C::Tram), 10)),
                (Key::of("railway"), "funicular", (Road(C::Funicular), 10)),
                (Key::of("railway"), "monorail", (Road(C::Monorail), 10)),
            ]
        },
    )
}

// ---------------------------------------------------------------------------
// Street label points
// ---------------------------------------------------------------------------

wire_kinds! {
    /// `kind` of street_labels_points.
    pub(super) enum StreetLabelPointKind {
        MotorwayJunction = "motorway_junction",
    }
}

pub(super) const STREET_LABEL_POINTS: &[KindRow] = kind_rows![(
    "highway",
    "motorway_junction",
    StreetLabelPointKind::MotorwayJunction
)];

pub(super) fn append_junction_attrs<'a>(
    tags: &Tags<'a>,
    profile: super::Profile,
    attrs: &mut SmallVec<[Attr<'a>; 8]>,
) {
    if let Some(v) = tags.get(k!("ref")) {
        attrs.push(attr_dyn(StrKey::Ref, v));
    }
    attrs.extend(name_attrs(tags, profile));
}

// ---------------------------------------------------------------------------
// Streets polygons labels
// ---------------------------------------------------------------------------

pub(super) const STREET_POLYGON_LABELS: &[KindRow] = kind_rows![
    ("aeroway", "runway", StreetClass::Runway),
    ("aeroway", "taxiway", StreetClass::Taxiway),
    ("highway", "pedestrian", StreetClass::Pedestrian),
    ("highway", "service", StreetClass::Service),
];

// ---------------------------------------------------------------------------
// Bridges
// ---------------------------------------------------------------------------

wire_kinds! {
    /// `kind` of bridges.
    pub(super) enum BridgeKind {
        Bridge = "bridge",
    }
}

pub(super) const BRIDGES: &[KindRow] = kind_rows![("man_made", "bridge", BridgeKind::Bridge)];

#[cfg(test)]
mod street_kind_tests {
    use super::{LinkClass, StreetClass};

    #[test]
    fn all_is_every_variant_in_order() {
        assert_eq!(StreetClass::ALL.len(), StreetClass::Rail as usize + 1);
        for (i, class) in StreetClass::ALL.into_iter().enumerate() {
            assert_eq!(class as usize, i);
            assert_eq!(StreetClass::from_name(class.as_str()), Some(class));
        }
        assert_eq!(LinkClass::ALL.len(), LinkClass::Tertiary as usize + 1);
        for (i, link) in LinkClass::ALL.into_iter().enumerate() {
            assert_eq!(link as usize, i);
            assert_eq!(link.as_str(), format!("{}_link", link.class().as_str()));
        }
    }

    /// Independent of the rank method: (name, class rank, is_rail).
    #[test]
    fn class_ranks_match_independent_fixture() {
        let fixture = [
            ("track", 0, false),
            ("footway", 1, false),
            ("steps", 2, false),
            ("path", 3, false),
            ("cycleway", 4, false),
            ("pedestrian", 5, false),
            ("living_street", 6, false),
            ("service", 7, false),
            ("busway", 8, false),
            ("bus_guideway", 9, false),
            ("taxiway", 10, false),
            ("runway", 11, false),
            ("unclassified", 12, false),
            ("residential", 13, false),
            ("tertiary", 14, false),
            ("secondary", 15, false),
            ("primary", 16, false),
            ("trunk", 17, false),
            ("motorway", 18, false),
            ("funicular", 19, true),
            ("monorail", 20, true),
            ("tram", 21, true),
            ("light_rail", 22, true),
            ("subway", 23, true),
            ("narrow_gauge", 24, true),
            ("rail", 25, true),
        ];
        assert_eq!(fixture.len(), StreetClass::ALL.len());
        for (name, rank, rail) in fixture {
            let class = StreetClass::from_name(name).expect("fixture class is a StreetClass");
            // layer=-128 tunnel link: the bottom stratum, class times two.
            assert_eq!(
                class.paint_rank(-128, true, true, false),
                rank * 2,
                "{name}"
            );
            assert_eq!(class.is_rail(), rail, "{name}");
        }
    }

    #[test]
    fn link_below_parent_and_bridge_above_tunnel() {
        let m = StreetClass::Motorway;
        assert!(m.paint_rank(0, true, false, false) < m.paint_rank(0, false, false, false));
        assert!(m.paint_rank(0, false, true, false) < m.paint_rank(0, false, false, true));
        assert_eq!(
            StreetClass::Rail.paint_rank(127, false, false, true),
            257 * 52 + 25 * 2 + 1
        );
        assert_eq!(
            StreetClass::Rail.paint_rank(i16::MAX, false, false, true),
            StreetClass::Rail.paint_rank(127, false, false, true)
        );
    }

    #[test]
    fn elevation_dominates_class() {
        use StreetClass::{Footway, Motorway, Residential};
        // A footway bridge paints above a ground motorway.
        assert!(
            Footway.paint_rank(0, false, false, true) > Motorway.paint_rank(0, false, false, false)
        );
        // A layer=1 road paints above a layer=0 motorway.
        assert!(
            Residential.paint_rank(1, false, false, false)
                > Motorway.paint_rank(0, false, false, false)
        );
        // A layer=0 bridge and a layer=1 surface road tie on elevation, so
        // class decides.
        assert!(
            Motorway.paint_rank(0, false, false, true)
                > Residential.paint_rank(1, false, false, false)
        );
        assert!(
            Residential.paint_rank(0, false, false, true)
                < Motorway.paint_rank(1, false, false, false)
        );
        // A layer=0 bridge paints above a layer=1 tunnel.
        assert!(
            Footway.paint_rank(0, false, false, true) > Motorway.paint_rank(1, false, true, false)
        );
        // Bridge takes precedence over tunnel.
        assert_eq!(
            Footway.paint_rank(0, false, true, true),
            Footway.paint_rank(0, false, false, true)
        );
    }
}
