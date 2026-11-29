// Water layers: water_polygons, water_polygons_labels, water_lines, water_lines_labels,
// dam_lines, dam_polygons, pier_lines, pier_polygons.

use super::attrs::{Attr, BoolKey, attr_bool};
use super::matcher::{KindRow, kind_rows};
use super::tags::Tags;
use super::{is_bridge, is_tunnel};
use smallvec::SmallVec;

wire_kinds! {
    /// `kind` of water_polygons and water_polygons_labels.
    pub(super) enum WaterPolygonKind {
        Water = "water",
        Glacier = "glacier",
        Riverbank = "riverbank",
        Dock = "dock",
        Canal = "canal",
        Reservoir = "reservoir",
        Basin = "basin",
    }
}

wire_kinds! {
    /// `kind` of water_lines and water_lines_labels.
    pub(super) enum WaterLineKind {
        Canal = "canal",
        River = "river",
        Stream = "stream",
        Ditch = "ditch",
    }
}

wire_kinds! {
    /// `kind` of dam_lines and dam_polygons.
    pub(super) enum DamKind {
        Dam = "dam",
    }
}

wire_kinds! {
    /// `kind` of pier_lines and pier_polygons.
    pub(super) enum PierKind {
        Pier = "pier",
        Breakwater = "breakwater",
        Groyne = "groyne",
    }
}

pub(super) const WATER_POLYGONS: &[KindRow] = kind_rows![
    ("natural", "water", WaterPolygonKind::Water),
    ("natural", "glacier", WaterPolygonKind::Glacier),
    ("waterway", "riverbank", WaterPolygonKind::Riverbank),
    ("waterway", "dock", WaterPolygonKind::Dock, 10),
    ("waterway", "canal", WaterPolygonKind::Canal, 10),
    ("landuse", "reservoir", WaterPolygonKind::Reservoir),
    ("landuse", "basin", WaterPolygonKind::Basin),
];

pub(super) const WATER_LINES: &[KindRow] = kind_rows![
    ("waterway", "canal", WaterLineKind::Canal),
    ("waterway", "river", WaterLineKind::River),
    ("waterway", "stream", WaterLineKind::Stream, 14),
    ("waterway", "ditch", WaterLineKind::Ditch, 14),
];

pub(super) const DAMS: &[KindRow] = kind_rows![("waterway", "dam", DamKind::Dam)];

pub(super) const PIERS: &[KindRow] = kind_rows![
    ("man_made", "pier", PierKind::Pier),
    ("man_made", "breakwater", PierKind::Breakwater),
    ("man_made", "groyne", PierKind::Groyne),
];

pub(super) fn append_flags<'a>(tags: &Tags<'a>, attrs: &mut SmallVec<[Attr<'a>; 8]>) {
    if is_tunnel(tags) {
        attrs.push(attr_bool(BoolKey::Tunnel, true));
    }
    if is_bridge(tags) {
        attrs.push(attr_bool(BoolKey::Bridge, true));
    }
}
