// Water layers: water_polygons, water_polygons_labels, water_lines, water_lines_labels,
// dam_lines, dam_polygons, pier_lines, pier_polygons.

use super::attrs::{Attr, BoolKey, attr_bool};
use super::matcher::{KindRow, kind_rows};
use super::tags::{Tags, k};
use super::{is_bridge, is_tunnel};
use crate::wire_format::KindId;
use smallvec::SmallVec;

wire_kinds! {
    /// `kind` of water_polygons and water_polygons_labels.
    pub(super) enum WaterPolygonKind {
        Water = "water",
        Glacier = "glacier",
        River = "river",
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
        /// Shortbread 1.1 only.
        Drain = "drain",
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

/// Shortbread 1.0 names both `waterway=riverbank` and `natural=water` with
/// `water=river` kind `river`, and gives no tie-breaker between overlapping
/// rows, so the row order below decides which key wins. `landuse=reservoir`
/// and `basin` come first and beat every other row, `natural=water` rivers
/// included, as in both reference generators. Below them the references
/// disagree (a `natural=glacier` riverbank is a glacier in
/// shortbread-tilemaker, a river in Planetiler); this order keeps the
/// glacier. Only a win for `natural=water` is refined, by
/// [`water_polygon_kind`].
///
/// No tunnel filter and no canal `area` gate, deliberately. Planetiler's Java
/// Shortbread profile drops tunnelled water areas (`tunnel=yes`,
/// `building_passage`, `covered=yes`) and takes a closed `waterway=canal` way
/// as a polygon only with `area=yes` or a multipolygon/boundary relation;
/// shortbread-tilemaker does neither, and the Planetiler sample schema does
/// neither. Shortbread 1.0 (1.1 and the 1.2 draft alike) lists these rows
/// with no tunnel exclusion and no area condition, so the text decides the
/// tunnel case. For a bare closed canal the references disagree on which
/// single reading wins (Planetiler: line only, shortbread-tilemaker: polygon
/// only), so the general closed-way rule in
/// `Hits::apply_closed_way_area_tag` holds: both readings unless `area` says
/// otherwise, as for dams and piers.
pub(super) const WATER_POLYGONS: &[KindRow] = kind_rows![
    ("landuse", "reservoir", WaterPolygonKind::Reservoir),
    ("landuse", "basin", WaterPolygonKind::Basin),
    ("natural", "water", WaterPolygonKind::Water),
    ("natural", "glacier", WaterPolygonKind::Glacier),
    ("waterway", "riverbank", WaterPolygonKind::River),
    ("waterway", "dock", WaterPolygonKind::Dock, 10),
    ("waterway", "canal", WaterPolygonKind::Canal, 10),
];

/// `natural=water` is a river when it carries `water=river` or also
/// `waterway=riverbank`. Like the row table, each key reads its first value.
pub(super) fn water_polygon_kind(tags: &Tags<'_>, kind: KindId) -> KindId {
    if kind == WaterPolygonKind::Water.kind_id()
        && (tags.get(k!("water")) == Some("river") || tags.get(k!("waterway")) == Some("riverbank"))
    {
        WaterPolygonKind::River.kind_id()
    } else {
        kind
    }
}

pub(super) const WATER_LINES: &[KindRow] = kind_rows![
    ("waterway", "canal", WaterLineKind::Canal),
    ("waterway", "river", WaterLineKind::River),
    ("waterway", "stream", WaterLineKind::Stream, 14),
    ("waterway", "ditch", WaterLineKind::Ditch, 14),
];

/// Shortbread 1.1 adds `waterway=drain` at 14+; 1.0 defines no drain kind.
pub(super) const WATER_LINES_1_1: &[KindRow] = kind_rows![
    ("waterway", "canal", WaterLineKind::Canal),
    ("waterway", "river", WaterLineKind::River),
    ("waterway", "stream", WaterLineKind::Stream, 14),
    ("waterway", "drain", WaterLineKind::Drain, 14),
    ("waterway", "ditch", WaterLineKind::Ditch, 14),
];

pub(super) const DAMS: &[KindRow] = kind_rows![("waterway", "dam", DamKind::Dam)];

pub(super) const PIERS: &[KindRow] = kind_rows![
    ("man_made", "pier", PierKind::Pier),
    ("man_made", "breakwater", PierKind::Breakwater),
    ("man_made", "groyne", PierKind::Groyne),
];

pub(super) fn append_flags<'a>(
    tags: &Tags<'a>,
    _: super::Profile,
    attrs: &mut SmallVec<[Attr<'a>; 8]>,
) {
    if is_tunnel(tags) {
        attrs.push(attr_bool(BoolKey::Tunnel, true));
    }
    if is_bridge(tags) {
        attrs.push(attr_bool(BoolKey::Bridge, true));
    }
}
