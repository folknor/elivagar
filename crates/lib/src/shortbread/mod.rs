//! Compiled Rust profile for the [Shortbread vector tile schema](https://shortbread.geofabrik.de/).
//!
//! `PROFILE` declares dispatch and metadata for the 26 layers. The layer
//! family modules supply the tag rows, classifiers and attribute functions:
//!
//! - `water` handles water polygons, lines and labels, dams and piers.
//! - `boundaries` handles boundaries and boundary labels.
//! - `place_labels` handles place labels.
//! - `land` handles land, sites, buildings and addresses.
//! - `streets` handles streets, street polygons, their labels and bridges.
//! - `transport` handles aerialways, ferries and public transport.
//! - `pois` handles points of interest.
//! - The ocean producer emits the ocean layer.
//!
//! `wire_kinds!` gives each `kind` variant its wire name and resolves its
//! sort-record dictionary ID at compile time. Land and street kinds also
//! supply the paint ranks used by matchers and recovered by [`crate::verify`].
//! `attr_keys!` declares each attribute key's wire ID, name and value type.
//! Typed constructors enforce the schema when the profile builds attributes.
//!
//! Matching produces provisional `Hits`. `Hits::finish` applies pending area
//! rules before handing `LayerMatch` values to emission. Boundary labels use
//! the projected area for `way_area` and the minimum zoom. The callback is
//! evaluated at most once per element and only when a rule needs it.
//!
//! `shortbread_tests.rs` is loaded through `#[path]` for profile tests.

use crate::geometry::polygon::{Area, MIN_POLY_AREA_AREA};
use crate::tiling::MAX_ZOOM;
#[cfg(test)]
use std::borrow::Cow;

/// Declares one family of `kind` attribute values: a `#[repr(u8)]` enum with
/// implicit discriminants in declaration order, `ALL` in that order, the wire
/// name per variant, and the `WireKind` impl `attr_kind` takes. Each
/// variant's dictionary id in `wire_format::KIND_VALUES` is computed in a
/// `const` block (the discriminant is a family-local index, not that id), so
/// a new kind missing from the dictionary fails the build: append it there
/// (never reorder) and bump `CHECKPOINT_VERSION`, since the table's ids land
/// in sort-record bytes. Names are asserted distinct at compile time.
/// Kind families are declared only through this macro; the sealed trait
/// keeps implementations inside `shortbread`, and the convention keeps them
/// inside the macro.
macro_rules! wire_kinds {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $($(#[$vmeta:meta])* $variant:ident = $wire:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u8)]
        $vis enum $name {
            $($(#[$vmeta])* $variant,)+
        }

        impl $name {
            /// Every variant in declaration order.
            pub const ALL: [Self; [$(stringify!($variant)),+].len()] = [$(Self::$variant),+];

            /// The `kind` attribute value on the wire.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)+
                }
            }

            const fn kind_id(self) -> crate::wire_format::KindId {
                match self {
                    $(Self::$variant => const { crate::wire_format::KindId::interned($wire) },)+
                }
            }
        }

        impl crate::shortbread::attrs::sealed::Sealed for $name {}

        impl crate::shortbread::WireKind for $name {
            fn kind_id(self) -> crate::wire_format::KindId {
                Self::kind_id(self)
            }
        }

        const _: () = {
            let all = $name::ALL;
            let mut i = 0;
            while i < all.len() {
                let mut j = i + 1;
                while j < all.len() {
                    assert!(
                        !crate::wire_format::const_str_eq(all[i].as_str(), all[j].as_str()),
                        concat!("two ", stringify!($name), " variants share a wire name")
                    );
                    j += 1;
                }
                i += 1;
            }
        };
    };
}

mod attrs;
pub(crate) mod boundaries;
mod land;
mod matcher;
pub(crate) mod osm_value;
mod place_labels;
pub(crate) mod pois;
mod streets;
mod tags;
mod transport;
mod types;
mod water;

pub(crate) use attrs::{Attr, AttrKey, AttrValue, ValueType, WireKind};
// Preserve the crate-internal facade for callers outside the profile.
#[allow(unused_imports)]
pub(crate) use attrs::{
    BoolKey, FloatKey, IntKey, StrKey, attr_bool, attr_dyn, attr_float, attr_int, attr_kind,
    name_attrs,
};
use matcher::{Matcher, Shape, TagMatcher};
pub(crate) use tags::Tags;
use tags::k;
pub use types::Layer;
pub(crate) use types::{
    GeomExpect, Hits, LayerMatch, OsmGeomType, PolygonPointStrategy, RankAttributes, RankError,
};

// ---------------------------------------------------------------------------
// Profile
// ---------------------------------------------------------------------------

/// The published Shortbread version a run follows. There is no default: a
/// run names its profile, and the archive records it as `config.profile`.
///
/// The versions share every layer, wire id and paint order; they differ
/// only in rules inside shared matchers, so each difference is a method
/// here, asked at the rule it changes. 1.1 against 1.0, from the published
/// texts: `pois` adds `amenity=fuel` and `leisure=park` and reads
/// `playground` and `dog_park` under `leisure` (addresses follow, being the
/// negation of `pois`); `water_lines` and their labels add `waterway=drain`;
/// a disputed relation counts with `admin_level` unset, 2 or 4; `streets`
/// replaces the raw `bicycle` and `horse` at z14 with four normalized access
/// attributes from z13; and `name_<lang>` attributes accompany a `name`.
/// The 1.2 text was an unreleased draft when 1.1 was added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    /// Shortbread 1.0, exactly as published.
    Shortbread1_0,
    /// Shortbread 1.1, released 2026-08-18.
    Shortbread1_1,
}

impl Profile {
    /// Every profile.
    pub const ALL: [Self; 2] = [Self::Shortbread1_0, Self::Shortbread1_1];

    /// The spelling the CLI takes and provenance records.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shortbread1_0 => "shortbread-1.0",
            Self::Shortbread1_1 => "shortbread-1.1",
        }
    }

    /// The profile a recorded `config.profile` names. `shortbread` is the
    /// spelling archives used before 1.1 existed, read as 1.0; new archives
    /// never write it.
    pub fn from_recorded(value: &str) -> Option<Self> {
        match value {
            "shortbread" => Some(Self::Shortbread1_0),
            other => other.parse().ok(),
        }
    }

    pub(crate) const fn is_1_1(self) -> bool {
        matches!(self, Self::Shortbread1_1)
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Profile {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str() == value)
            .ok_or_else(|| {
                format!("unknown profile {value:?}: expected shortbread-1.0 or shortbread-1.1")
            })
    }
}

impl serde::Serialize for Profile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

type PaintRank = fn(&RankAttributes<'_>) -> Result<u8, RankError>;

/// A layer's within-layer paint order, carried by the sort key's 16-bit
/// rank: smaller ranks are emitted first and painted below. For the
/// tag-ranked orders assembly also keeps ranks apart when it consolidates
/// features (`tile_model::compile_layer`), so no feature, nor line merge,
/// spans two ranks.
#[derive(Clone, Copy)]
enum PaintOrder {
    /// Every match carries rank 0.
    Unordered,
    /// The rank is a function of the match's output attributes, so `verify`
    /// recovers it from a decoded tile and checks it in wire order.
    Attributes(PaintRank),
    /// The rank is the OSM `layer` tag (`layer_tag_rank`), minted by the
    /// generic row matcher. The tag is not an output attribute, so the order
    /// cannot be recovered from an archive and `verify` does not check it;
    /// fixtures pin it source to wire.
    LayerTag,
    /// The rank is the Shortbread street z-order (`StreetClass::paint_rank`),
    /// minted by the street matchers: elevation-major over the OSM `layer`
    /// tag plus bridge and tunnel, then class and link. The `layer` tag is
    /// hidden at every zoom, so, as for `LayerTag`, `verify` does not check
    /// it and fixtures pin it.
    StreetZOrder,
}

/// The OSM `layer` tag as a signed integer, for layers Shortbread sorts by
/// it in ascending order with a default of 0.
///
/// The value is a signed integer after trimming (`+1` accepted). Missing,
/// empty or non-integer values (`0.5`, `1;2`, words) take the default 0:
/// the comma-stripping `osm_value::parse_int` is deliberately not used, as
/// it would read `1,2` as 12. Values clamp to -128..=127, so every layer an
/// OSM mapper plausibly uses keeps a stratum of its own, unlike tilemaker's
/// +-7 clamp; integers beyond the clamp, including those past the i64
/// range, collapse at the ends and share a rank there.
pub(crate) fn layer_tag(value: Option<&str>) -> i16 {
    use std::num::IntErrorKind;
    let layer = value.map_or(0, |raw| {
        let raw = raw.trim();
        // The parser reports overflow as soon as the digits it has read
        // overflow, before seeing trailing junk, so the token shape is
        // checked first: a long digit run followed by junk is invalid.
        let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return 0;
        }
        match raw.parse::<i64>() {
            Ok(layer) => layer,
            Err(err) => match err.kind() {
                IntErrorKind::PosOverflow => i64::MAX,
                IntErrorKind::NegOverflow => i64::MIN,
                _ => 0,
            },
        }
    });
    i16::try_from(layer.clamp(-128, 127)).expect("clamped layer fits an i16")
}

/// The rank of an OSM `layer` tag (`layer_tag`) for `water_lines`: the
/// clamped layer offset to 0..=255, ground at 128.
pub(crate) fn layer_tag_rank(value: Option<&str>) -> u16 {
    u16::try_from(layer_tag(value) + 128).expect("clamped layer is at least -128")
}

/// The per-zoom polygon area drop for a layer.
///
/// The start-zoom rule (`polygon_z_start_base`: delay the first zoom while
/// the bbox diagonal is under one rendered pixel) and this area rule are
/// different tests. Every layer keeps the start rule, so the layer root
/// choice is unchanged; `Exempt` only skips the area drop, keeping long,
/// thin street polygons and bridges that clear the extent test. This is
/// intended and output neutral, and applies to ways and relation
/// components alike.
#[derive(Clone, Copy)]
pub(crate) enum MinAreaPolicy {
    Standard,
    Exempt,
}

impl MinAreaPolicy {
    pub(crate) const fn at(self, z: u8) -> Area {
        if z >= MAX_ZOOM || matches!(self, Self::Exempt) {
            Area::ZERO
        } else {
            MIN_POLY_AREA_AREA
        }
    }
}

struct LayerSpec {
    keep_subpixel_lines: bool,
    polygon_min_area: MinAreaPolicy,
    layer: Layer,
    name: &'static str,
    tile_order: u8,
    min_zoom: u8,
    fanout_cap: bool,
    accepts: &'static [OsmGeomType],
    polygon_point: Option<PolygonPointStrategy>,
    fields: &'static [AttrKey],
    matcher: Matcher,
    paint_order: PaintOrder,
    descending_by: Option<AttrKey>,
}

impl LayerSpec {
    const fn accepts(&self, geom: OsmGeomType) -> bool {
        let mut index = 0;
        while index < self.accepts.len() {
            if self.accepts[index] as u8 == geom as u8 {
                return true;
            }
            index += 1;
        }
        false
    }
}

// This list is in archived MVT tile order. The explicit order is checked
// against the layer ID because the ID also controls the wire sort key.
macro_rules! define_layers {
    (
        $(
            $variant:ident,
            $name:literal,
            tile_order = $tile_order:literal,
            min_zoom = $min_zoom:literal,
            fanout_cap = $fanout_cap:literal,
            keep_subpixel_lines = $keep:literal,
            polygon_min_area = $area:ident,
            accepts = [$($accepted_geom:ident),*],
            polygon_point = $polygon_point:expr,
            fields = [$($field:ident),*],
            matcher = $matcher:expr,
            paint_order = $paint_order:expr,
            descending_by = $descending_by:expr;
        )*
    ) => {
        const LAYER_COUNT: usize = [$(stringify!($variant)),*].len();

        static PROFILE: [LayerSpec; LAYER_COUNT] = [
            $(LayerSpec {
                layer: Layer::$variant,
                name: $name,
                tile_order: $tile_order,
                min_zoom: $min_zoom,
                fanout_cap: $fanout_cap,
                keep_subpixel_lines: $keep,
                polygon_min_area: MinAreaPolicy::$area,
                accepts: &[$(OsmGeomType::$accepted_geom),*],
                polygon_point: $polygon_point,
                fields: &[$(AttrKey::$field),*],
                matcher: $matcher,
                paint_order: $paint_order,
                descending_by: $descending_by,
            },)*
        ];

        impl Layer {
            const fn spec(self) -> &'static LayerSpec {
                &PROFILE[self as usize]
            }

            /// All layers in archived MVT tile order.
            pub const ALL: [Layer; LAYER_COUNT] = [$(Self::$variant),*];

            /// MVT tile order. This currently matches the wire ID.
            pub const fn tile_order(self) -> u8 {
                self.spec().tile_order
            }

            /// Minimum zoom floor for features in this layer, and the
            /// `minzoom` the archive metadata advertises for it.
            pub const fn min_zoom(self) -> u8 {
                self.spec().min_zoom
            }

            /// Whether OSM polygon emission consults this layer's fanout cap.
            pub const fn supports_fanout_cap(self) -> bool {
                self.spec().fanout_cap
            }

            pub(crate) const fn keeps_subpixel_lines(self) -> bool {
                self.spec().keep_subpixel_lines
            }

            pub(crate) const fn polygon_min_area(self) -> MinAreaPolicy {
                self.spec().polygon_min_area
            }

            /// Whether this layer's matcher accepts this OSM geometry kind.
            pub(crate) const fn accepts(self, geom_type: OsmGeomType) -> bool {
                self.spec().accepts(geom_type)
            }

            /// Area point placement policy for point features derived from polygons.
            pub(crate) const fn polygon_point_strategy(self) -> Option<PolygonPointStrategy> {
                self.spec().polygon_point
            }

            /// Current coarse geometry expectation used by the emitter.
            pub(crate) const fn polygon_point_geom_expect(self) -> GeomExpect {
                match self.polygon_point_strategy() {
                    Some(strategy) => strategy.geom_expect(),
                    None => panic!("layer has no polygon point strategy"),
                }
            }

            /// The point geometry for a layer accepting both nodes and areas.
            fn point_geom_expect(self, geom: OsmGeomType) -> GeomExpect {
                if geom == OsmGeomType::Node {
                    GeomExpect::Point
                } else {
                    self.polygon_point_geom_expect()
                }
            }

            /// MVT layer name string.
            pub const fn name(self) -> &'static str {
                self.spec().name
            }

            /// Parse an MVT layer name into a Layer variant.
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$variant),)*
                    _ => None,
                }
            }

            /// The attribute keys the layer declares under `profile`. Only
            /// `streets` differs between profiles (1.1's access attributes).
            pub(crate) const fn allowed_keys(self, profile: Profile) -> &'static [AttrKey] {
                match (self, profile) {
                    (Self::Streets, Profile::Shortbread1_1) => streets::STREETS_FIELDS_1_1,
                    _ => self.spec().fields,
                }
            }

            /// Whether the layer declares the same keys under every profile.
            pub(crate) fn fields_are_profile_independent(self) -> bool {
                Profile::ALL
                    .iter()
                    .all(|&p| self.allowed_keys(p) == self.allowed_keys(Profile::Shortbread1_0))
            }

            /// Canonical TileJSON field map under `profile`. Numeric types
            /// share Number.
            pub fn fields(self, profile: Profile) -> std::collections::BTreeMap<String, String> {
                self.allowed_keys(profile).iter().map(|key| {
                    let ty = match key.value_type() {
                        ValueType::Str => "String",
                        ValueType::Int | ValueType::Float => "Number",
                        ValueType::Bool => "Boolean",
                    };
                    (key.name().to_owned(), ty.to_owned())
                }).collect()
            }

            /// Total number of layers.
            pub const fn count() -> usize {
                LAYER_COUNT
            }
        }

        const _: () = {
            $(
                assert!(Layer::$variant as u8 == $tile_order);
                assert!(Layer::ALL[$tile_order] as u8 == $tile_order);
            )*
        };
    };
}

define_layers! {
    WaterPolygons, "water_polygons",
        tile_order = 0, min_zoom = 4, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Kind, WayArea],
        matcher = Matcher::Rows(
            TagMatcher::new(water::WATER_POLYGONS, Shape::Polygon)
                .refine_kind(water::water_polygon_kind)
                .way_area(),
        ),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    WaterPolygonsLabels, "water_polygons_labels",
        tile_order = 1, min_zoom = 14, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = Some(PolygonPointStrategy::Centroid),
        fields = [Kind, Name, NameEn, NameDe, WayArea],
        matcher = Matcher::Rows(
            TagMatcher::new(water::WATER_POLYGONS, Shape::Point)
                .refine_kind(water::water_polygon_kind)
                .named().way_area(),
        ),
        paint_order = PaintOrder::Unordered,
        descending_by = Some(AttrKey::WayArea);
    WaterLines, "water_lines",
        tile_order = 2, min_zoom = 9, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind, Tunnel, Bridge],
        matcher = Matcher::Rows(
            TagMatcher::new(water::WATER_LINES, Shape::Line)
                .rows_1_1(water::WATER_LINES_1_1)
                .with_attrs(water::append_flags),
        ),
        paint_order = PaintOrder::LayerTag,
        descending_by = None;
    WaterLinesLabels, "water_lines_labels",
        tile_order = 3, min_zoom = 12, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind, Tunnel, Bridge, Name, NameEn, NameDe],
        matcher = Matcher::Rows(
            TagMatcher::new(water::WATER_LINES, Shape::Line)
                .rows_1_1(water::WATER_LINES_1_1)
                .named().with_attrs(water::append_flags),
        ),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    DamLines, "dam_lines",
        tile_order = 4, min_zoom = 12, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Rows(TagMatcher::new(water::DAMS, Shape::Line).any_value()),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    DamPolygons, "dam_polygons",
        tile_order = 5, min_zoom = 12, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Rows(TagMatcher::new(water::DAMS, Shape::Polygon).any_value()),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    PierLines, "pier_lines",
        tile_order = 6, min_zoom = 12, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Rows(TagMatcher::new(water::PIERS, Shape::Line)),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    PierPolygons, "pier_polygons",
        tile_order = 7, min_zoom = 12, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Rows(TagMatcher::new(water::PIERS, Shape::Polygon)),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Boundaries, "boundaries",
        tile_order = 8, min_zoom = 0, fanout_cap = false,
        keep_subpixel_lines = true,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [AdminLevel, Maritime, Disputed],
        matcher = Matcher::Element(|tags, _, _, boundary, _, out| {
            boundaries::match_boundaries_line(tags, boundary, out);
        }),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    BoundaryLabels, "boundary_labels",
        tile_order = 9, min_zoom = 2, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = Some(PolygonPointStrategy::PointOnSurface),
        fields = [AdminLevel, WayArea, Name, NameEn, NameDe],
        matcher = Matcher::Tags(boundaries::match_boundary_labels),
        paint_order = PaintOrder::Unordered,
        descending_by = Some(AttrKey::WayArea);
    PlaceLabels, "place_labels",
        tile_order = 10, min_zoom = 4, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [Node], polygon_point = None,
        fields = [Kind, Population, Name, NameEn, NameDe],
        matcher = Matcher::Tags(place_labels::match_place_labels),
        paint_order = PaintOrder::Unordered,
        descending_by = Some(AttrKey::Population);
    Land, "land",
        tile_order = 11, min_zoom = 7, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Element(|tags, geom, _, _, _, out| land::match_land(tags, geom, out)),
        paint_order = PaintOrder::Attributes(land::recover_paint_rank),
        descending_by = None;
    Sites, "sites",
        tile_order = 12, min_zoom = 14, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Rows(TagMatcher::new(land::SITES, Shape::Polygon).any_value()),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Buildings, "buildings",
        tile_order = 13, min_zoom = 14, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Dummy],
        matcher = Matcher::Tags(land::match_buildings),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Addresses, "addresses",
        tile_order = 14, min_zoom = 14, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [Node, ClosedWay, MultiPolygon], polygon_point = Some(PolygonPointStrategy::CentroidIfConvex),
        fields = [Housename, Housenumber],
        matcher = Matcher::Element(|tags, geom, _, _, profile, out| {
            land::match_addresses(tags, geom, profile, out);
        }),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Streets, "streets",
        tile_order = 15, min_zoom = 5, fanout_cap = false,
        keep_subpixel_lines = true,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind, Link, Rail, Tunnel, Bridge, Oneway, OnewayReverse, Tracktype, Surface, Service, Bicycle, Horse],
        matcher = Matcher::Tags(streets::match_streets_line),
        paint_order = PaintOrder::StreetZOrder,
        descending_by = None;
    StreetPolygons, "street_polygons",
        tile_order = 16, min_zoom = 11, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Exempt,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Kind, Bridge, Tunnel, Service, Surface],
        matcher = Matcher::Tags(streets::match_street_polygons),
        paint_order = PaintOrder::StreetZOrder,
        descending_by = None;
    StreetLabels, "street_labels",
        tile_order = 17, min_zoom = 10, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind, Ref, RefRows, RefCols, Tunnel, Name, NameEn, NameDe],
        matcher = Matcher::Tags(streets::match_street_labels_line),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    StreetLabelsPoints, "street_labels_points",
        tile_order = 18, min_zoom = 12, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [Node], polygon_point = None,
        fields = [Kind, Ref, Name, NameEn, NameDe],
        matcher = Matcher::Rows(
            TagMatcher::new(streets::STREET_LABEL_POINTS, Shape::Point)
                .any_value().with_attrs(streets::append_junction_attrs),
        ),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    StreetsPolygonsLabels, "streets_polygons_labels",
        tile_order = 19, min_zoom = 14, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [ClosedWay, MultiPolygon], polygon_point = Some(PolygonPointStrategy::PointOnSurface),
        fields = [Kind, Name, NameEn, NameDe],
        matcher = Matcher::Rows(
            TagMatcher::new(streets::STREET_POLYGON_LABELS, Shape::Point).any_value().named(),
        ),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Bridges, "bridges",
        tile_order = 20, min_zoom = 12, fanout_cap = true,
        keep_subpixel_lines = false,
        polygon_min_area = Exempt,
        accepts = [ClosedWay, MultiPolygon], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Rows(TagMatcher::new(streets::BRIDGES, Shape::Polygon).any_value()),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Aerialways, "aerialways",
        tile_order = 21, min_zoom = 12, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind],
        matcher = Matcher::Rows(TagMatcher::new(transport::AERIALWAYS, Shape::Line)),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Ferries, "ferries",
        tile_order = 22, min_zoom = 10, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [OpenWay, ClosedWay], polygon_point = None,
        fields = [Kind, Name, NameEn, NameDe],
        matcher = Matcher::Tags(transport::match_ferries),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    PublicTransport, "public_transport",
        tile_order = 23, min_zoom = 11, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [Node, ClosedWay, MultiPolygon], polygon_point = Some(PolygonPointStrategy::PointOnSurface),
        fields = [Kind, Iata, Name, NameEn, NameDe],
        matcher = Matcher::Rows(
            TagMatcher::new(transport::PUBLIC_TRANSPORT, Shape::Point)
                .any_value().with_attrs(transport::append_public_transport_attrs),
        ),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Pois, "pois",
        tile_order = 24, min_zoom = 14, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [Node, ClosedWay, MultiPolygon], polygon_point = Some(PolygonPointStrategy::PointOnSurface),
        fields = [Name, NameEn, NameDe, Housename, Housenumber, Amenity, Highway, Office, Leisure, ManMade, Tourism, Cuisine, Vending, Religion, Denomination, Sport, TowerType, Information, Shop, Emergency, Historic, Atm, RecyclingGlassBottles, RecyclingPaper, RecyclingClothes, RecyclingScrapMetal],
        matcher = Matcher::Element(|tags, geom, _, _, profile, out| {
            pois::match_pois(tags, geom, profile, out);
        }),
        paint_order = PaintOrder::Unordered,
        descending_by = None;
    Ocean, "ocean",
        tile_order = 25, min_zoom = 0, fanout_cap = false,
        keep_subpixel_lines = false,
        polygon_min_area = Standard,
        accepts = [], polygon_point = None,
        fields = [],
        matcher = Matcher::External,
        paint_order = PaintOrder::Unordered,
        descending_by = None;
}

const fn accepted_layer_set(geom_type: OsmGeomType) -> ([Layer; LAYER_COUNT], usize) {
    let mut accepted = [Layer::Ocean; LAYER_COUNT];
    let mut count = 0;
    let mut index = 0;
    while index < LAYER_COUNT {
        let spec = &PROFILE[index];
        if spec.layer.accepts(geom_type) {
            accepted[count] = spec.layer;
            count += 1;
        }
        index += 1;
    }
    (accepted, count)
}

// Pre-filter the profile once per geometry, preserving table order.
const NODE_LAYER_SET: ([Layer; LAYER_COUNT], usize) = accepted_layer_set(OsmGeomType::Node);
const OPEN_WAY_LAYER_SET: ([Layer; LAYER_COUNT], usize) = accepted_layer_set(OsmGeomType::OpenWay);
const CLOSED_WAY_LAYER_SET: ([Layer; LAYER_COUNT], usize) =
    accepted_layer_set(OsmGeomType::ClosedWay);
const MULTIPOLYGON_LAYER_SET: ([Layer; LAYER_COUNT], usize) =
    accepted_layer_set(OsmGeomType::MultiPolygon);

// ---------------------------------------------------------------------------
// Core dispatch
// ---------------------------------------------------------------------------

/// Whether relation members can supply area geometry (including unmatched areas).
pub(crate) fn is_area_relation(tags: &Tags<'_>) -> bool {
    matches!(tags.get(k!("type")), Some("multipolygon" | "boundary"))
}

/// The shared profile gate for storing and consuming area-relation member ways.
pub(crate) fn area_relation_matches<'a>(tags: &Tags<'a>, profile: Profile) -> Option<Hits<'a>> {
    if !is_area_relation(tags) {
        return None;
    }
    let matches = match_element(tags, OsmGeomType::MultiPolygon, None, profile);
    (!matches.is_empty()).then_some(matches)
}

fn layers_for_geometry(geom_type: OsmGeomType) -> &'static [Layer] {
    let (layers, count) = match geom_type {
        OsmGeomType::Node => &NODE_LAYER_SET,
        OsmGeomType::OpenWay => &OPEN_WAY_LAYER_SET,
        OsmGeomType::ClosedWay => &CLOSED_WAY_LAYER_SET,
        OsmGeomType::MultiPolygon => &MULTIPOLYGON_LAYER_SET,
    };
    &layers[..*count]
}

/// Match an OSM element against all Shortbread layers, returning every match.
/// `boundary` is what the element's parent boundary relations fold onto a
/// member way (`None` for nodes, relations and unrelated ways); the
/// boundaries layer resolves it with the way's own tags.
pub(crate) fn match_element<'a>(
    tags: &Tags<'a>,
    geom_type: OsmGeomType,
    boundary: Option<boundaries::BoundaryMeta>,
    profile: Profile,
) -> Hits<'a> {
    match_way(
        tags,
        geom_type,
        geom_type == OsmGeomType::ClosedWay,
        boundary,
        profile,
    )
}

/// [`match_element`] with source closure stated apart from the geometry
/// type. `geom_type` selects the layer set: `ClosedWay` only for a ring with
/// the four points a fill needs. `source_closed` says the element is a way
/// whose first and last refs are one node, which is what decides whether its
/// own `area` tag is read, as Planetiler's OSM reader does (`canBeLine` is
/// false for any id-closed way tagged `area=yes`, whatever its point count).
/// A 2 or 3 point out-and-back way, or a ring shortened by missing refs, is
/// therefore matched with the open-way layers and still loses its lines to
/// `area=yes`. Every open-way layer draws a line, so `area=no` removes
/// nothing there.
#[hotpath::measure]
pub(crate) fn match_way<'a>(
    tags: &Tags<'a>,
    geom_type: OsmGeomType,
    source_closed: bool,
    boundary: Option<boundaries::BoundaryMeta>,
    profile: Profile,
) -> Hits<'a> {
    debug_assert!(
        geom_type != OsmGeomType::ClosedWay || source_closed,
        "a ring is source-closed"
    );
    let mut out = Hits::new();
    for &layer in layers_for_geometry(geom_type) {
        let spec = layer.spec();
        spec.matcher.emit(
            layer,
            tags,
            geom_type,
            source_closed,
            boundary,
            profile,
            &mut out,
        );
    }
    // Relations take their area reading from their type; only a way's own
    // `area` tag picks between its line and area readings.
    if source_closed {
        out.apply_closed_way_area_tag(tags.get(k!("area")));
    }
    #[cfg(test)]
    out.check_matches(geom_type, profile);
    out
}

// ---------------------------------------------------------------------------
// Shared tag predicates
// ---------------------------------------------------------------------------

/// The Shortbread 1.0 tunnel rule, which every tunnel-carrying layer shares:
/// `tunnel` yes or building_passage, or `covered=yes`, false otherwise. The
/// authors' Tilemaker profile (`toTunnelBool`) also accepts
/// `tunnel=culvert`; that is a departure from the published text, which is
/// exhaustive here and leaves no gap for the profile to break a tie in, so
/// culvert is deliberately not a tunnel.
fn is_tunnel(tags: &Tags<'_>) -> bool {
    tags.has_any(k!("tunnel"), &["yes", "building_passage"]) || tags.has_value(k!("covered"), "yes")
}

fn is_bridge(tags: &Tags<'_>) -> bool {
    tags.has_any(
        k!("bridge"),
        &[
            "yes",
            "viaduct",
            "boardwalk",
            "cantilever",
            "covered",
            "low_water_crossing",
            "movable",
            "trestle",
        ],
    )
}

fn has_name(tags: &Tags<'_>) -> bool {
    tags.get(k!("name")).is_some_and(|v| !v.is_empty())
}

// ---------------------------------------------------------------------------
// Paint-order recovery
// ---------------------------------------------------------------------------

pub use land::LandKind;
pub use streets::{LinkClass, StreetClass, StreetKind};

impl Layer {
    /// Whether the layer's paint order is recoverable from its output
    /// attributes, so `verify` can check it: smaller `LayerMatch::paint_rank`
    /// values are emitted first and painted below. A layer ranked by tags
    /// that are not output attributes is ordered but not recoverable.
    pub(crate) const fn has_recoverable_paint_order(self) -> bool {
        matches!(self.spec().paint_order, PaintOrder::Attributes(_))
    }

    /// Whether the generic row matcher mints the rank from the OSM `layer`
    /// tag.
    pub(crate) const fn ranks_by_layer_tag(self) -> bool {
        matches!(self.spec().paint_order, PaintOrder::LayerTag)
    }

    /// Whether the rank comes from tags hidden in the output, so the rank
    /// itself must keep features apart in consolidation and cannot be
    /// checked against attributes.
    pub(crate) const fn ranks_by_hidden_tags(self) -> bool {
        matches!(
            self.spec().paint_order,
            PaintOrder::LayerTag | PaintOrder::StreetZOrder
        )
    }

    /// Recover the producer's paint rank from decoded attributes, through the
    /// same kind methods the matchers call. `Ok(None)` means the rank is not
    /// a function of attributes (unordered, or ranked by hidden tags); a
    /// recoverable layer with an unknown kind is an error.
    pub(crate) fn paint_rank_for(
        self,
        attrs: &RankAttributes<'_>,
    ) -> Result<Option<u8>, RankError> {
        match self.spec().paint_order {
            PaintOrder::Attributes(rank) => rank(attrs).map(Some),
            PaintOrder::Unordered | PaintOrder::LayerTag | PaintOrder::StreetZOrder => Ok(None),
        }
    }

    /// The numeric attribute the Shortbread 1.0 text sorts this layer's
    /// features by, largest first: `way_area` for water and boundary labels,
    /// `population` for place labels. The paint rank cannot carry it (8 bits,
    /// and an exact f64 order does not fit the sort key at all), so assembly
    /// applies it to the finished layer model in `tile_model::compile_layer`
    /// with a stable sort, keeping the total record order as the tie-break,
    /// and `verify` checks it in wire order.
    pub(crate) const fn descending_by(self) -> Option<AttrKey> {
        self.spec().descending_by
    }
}

/// Parse an integer tag using the locale policy in `osm_value::parse_int`.
fn parse_i64(s: &str) -> Option<i64> {
    osm_value::parse_int(s)
}

// ---------------------------------------------------------------------------
// Tests (see shortbread_tests.rs)
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "../shortbread_tests.rs"]
mod tests;

#[cfg(test)]
mod fixture_tests;

impl std::str::FromStr for Layer {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::from_name(name).ok_or_else(|| format!("unknown layer name: '{name}'"))
    }
}
