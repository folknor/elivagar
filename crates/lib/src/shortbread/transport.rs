// Transport layers: aerialways, ferries, public_transport.

use super::attrs::{Attr, StrKey, attr_dyn, attr_kind, name_attrs};
use super::matcher::{KindRow, kind_rows};
use super::tags::{Tags, k};
use super::types::{GeomExpect, Hits, Layer, LayerMatch};
use smallvec::{SmallVec, smallvec};

wire_kinds! {
    /// `kind` of aerialways: the OSM `aerialway` value, unchanged.
    pub(super) enum AerialwayKind {
        CableCar = "cable_car",
        Gondola = "gondola",
        Goods = "goods",
        ChairLift = "chair_lift",
        DragLift = "drag_lift",
        TBar = "t-bar",
        JBar = "j-bar",
        Platter = "platter",
        RopeTow = "rope_tow",
    }
}

wire_kinds! {
    /// `kind` of ferries.
    pub(super) enum FerryKind {
        Ferry = "ferry",
    }
}

wire_kinds! {
    /// `kind` of public_transport.
    pub(super) enum PublicTransportKind {
        Aerodrome = "aerodrome",
        Helipad = "helipad",
        BusStation = "bus_station",
        FerryTerminal = "ferry_terminal",
        Station = "station",
        Halt = "halt",
        TramStop = "tram_stop",
        BusStop = "bus_stop",
        AerialwayStation = "aerialway_station",
    }
}

// ---------------------------------------------------------------------------
// Aerialways
// ---------------------------------------------------------------------------

pub(super) const AERIALWAYS: &[KindRow] = kind_rows![
    ("aerialway", "cable_car", AerialwayKind::CableCar),
    ("aerialway", "gondola", AerialwayKind::Gondola),
    ("aerialway", "goods", AerialwayKind::Goods),
    ("aerialway", "chair_lift", AerialwayKind::ChairLift),
    ("aerialway", "drag_lift", AerialwayKind::DragLift),
    ("aerialway", "t-bar", AerialwayKind::TBar),
    ("aerialway", "j-bar", AerialwayKind::JBar),
    ("aerialway", "platter", AerialwayKind::Platter),
    ("aerialway", "rope_tow", AerialwayKind::RopeTow),
];

// ---------------------------------------------------------------------------
// Ferries
// ---------------------------------------------------------------------------

pub(super) fn match_ferries<'a>(tags: &Tags<'a>, profile: super::Profile, out: &mut Hits<'a>) {
    if !tags.has_value(k!("route"), "ferry") {
        return;
    }
    let min_zoom = if tags.get(k!("motor_vehicle")) == Some("no") {
        12
    } else {
        10
    };
    let mut attrs = smallvec![attr_kind(FerryKind::Ferry)];
    attrs.extend(name_attrs(tags, profile));
    out.push(LayerMatch {
        layer: Layer::Ferries,
        min_zoom,
        geom_expect: GeomExpect::Line,
        paint_rank: 0,
        attrs,
    });
}

// ---------------------------------------------------------------------------
// Public transport
// ---------------------------------------------------------------------------

// Match allowed key/value pairs in coalesce priority. An unrelated value
// such as aeroway=gate must not mask a match on railway=halt.
pub(super) const PUBLIC_TRANSPORT: &[KindRow] = kind_rows![
    ("aeroway", "aerodrome", PublicTransportKind::Aerodrome, 11),
    ("aeroway", "helipad", PublicTransportKind::Helipad, 13),
    (
        "amenity",
        "bus_station",
        PublicTransportKind::BusStation,
        13
    ),
    (
        "amenity",
        "ferry_terminal",
        PublicTransportKind::FerryTerminal,
        12
    ),
    ("railway", "station", PublicTransportKind::Station, 13),
    ("railway", "halt", PublicTransportKind::Halt, 13),
    ("railway", "tram_stop", PublicTransportKind::TramStop, 14),
    ("highway", "bus_stop", PublicTransportKind::BusStop, 14),
    (
        "aerialway",
        "station",
        PublicTransportKind::AerialwayStation,
        13
    ),
];

pub(super) fn append_public_transport_attrs<'a>(
    tags: &Tags<'a>,
    profile: super::Profile,
    attrs: &mut SmallVec<[Attr<'a>; 8]>,
) {
    attrs.extend(name_attrs(tags, profile));
    if let Some(v) = tags.get(k!("iata")) {
        attrs.push(attr_dyn(StrKey::Iata, v));
    }
}
