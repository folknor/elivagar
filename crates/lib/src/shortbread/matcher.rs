use super::Profile;
use super::attrs::{Attr, attr_kind_id, name_attrs};
use super::boundaries;
use super::has_name;
use super::tags::{Key, Tags, k};
use super::types::{AreaRule, GeomExpect, Hits, Layer, LayerMatch, OsmGeomType};
use crate::wire_format::KindId;
use smallvec::{SmallVec, smallvec};

pub(super) type TagRow<T> = (Key, &'static str, T);
pub(super) type KindRow = TagRow<(KindId, Option<u8>)>;
type MatchAttrs<'a> = SmallVec<[Attr<'a>; 8]>;
/// Tags, the geometry type that selected the layer set, whether the element
/// is a way whose first and last refs are one node (see `match_way`), the
/// boundary relations' fold onto a member way, and the run's profile.
type ElementMatcher = for<'a> fn(
    &Tags<'a>,
    OsmGeomType,
    bool,
    Option<boundaries::BoundaryMeta>,
    Profile,
    &mut Hits<'a>,
);
/// Appends attributes borrowed from the element's tags.
type AttrsFn = for<'a> fn(&Tags<'a>, Profile, &mut MatchAttrs<'a>);

macro_rules! kind_rows {
    ($(($key:literal, $value:literal, $kind:path $(, $zoom:literal)?)),+ $(,)?) => {
        &[$(($crate::shortbread::tags::Key::of($key), $value, (($kind).kind_id(), kind_rows!(@zoom $($zoom)?)))),+]
    };
    (@zoom $zoom:literal) => { Some($zoom) };
    (@zoom) => { None };
}
pub(super) use kind_rows;

pub(super) enum Matcher {
    Rows(TagMatcher),
    Tags(for<'a> fn(&Tags<'a>, Profile, &mut Hits<'a>)),
    Element(ElementMatcher),
    External,
}

impl Matcher {
    // One dispatch over the element's facts; a struct for them would be
    // built and taken apart at every layer of every element.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit<'a>(
        &self,
        layer: Layer,
        tags: &Tags<'a>,
        geom: OsmGeomType,
        source_closed: bool,
        boundary: Option<boundaries::BoundaryMeta>,
        profile: Profile,
        out: &mut Hits<'a>,
    ) {
        match self {
            Self::Rows(matcher) => matcher.emit(layer, tags, geom, profile, out),
            Self::Tags(matcher) => matcher(tags, profile, out),
            Self::Element(matcher) => matcher(tags, geom, source_closed, boundary, profile, out),
            Self::External => unreachable!("external layers do not accept OSM geometry"),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Shape {
    Point,
    Line,
    Polygon,
}

pub(super) struct TagMatcher {
    rows: &'static [KindRow],
    /// The rows under Shortbread 1.1, where they differ from `rows`.
    rows_1_1: Option<&'static [KindRow]>,
    shape: Shape,
    any_value: bool,
    require_name: bool,
    way_area: bool,
    attrs: Option<AttrsFn>,
    refine: Option<RefineFn>,
}

/// Rewrites the winning row's kind from tags beyond the row's own pair,
/// keeping the row's eligibility and zoom.
type RefineFn = fn(&Tags<'_>, KindId) -> KindId;

impl TagMatcher {
    pub(super) const fn new(rows: &'static [KindRow], shape: Shape) -> Self {
        Self {
            rows,
            rows_1_1: None,
            shape,
            any_value: false,
            require_name: false,
            way_area: false,
            attrs: None,
            refine: None,
        }
    }

    /// Refine the matched kind with a second look at the tags.
    pub(super) const fn refine_kind(mut self, refine: RefineFn) -> Self {
        self.refine = Some(refine);
        self
    }

    /// Match `rows` under Shortbread 1.1 instead.
    pub(super) const fn rows_1_1(mut self, rows: &'static [KindRow]) -> Self {
        self.rows_1_1 = Some(rows);
        self
    }

    /// Accept listed values even after an earlier tag with the same key.
    pub(super) const fn any_value(mut self) -> Self {
        self.any_value = true;
        self
    }

    /// Require a nonempty name and append name attributes after kind.
    pub(super) const fn named(mut self) -> Self {
        self.require_name = true;
        self
    }

    /// Add the measured area as `way_area` once `Hits::finish` has it.
    pub(super) const fn way_area(mut self) -> Self {
        self.way_area = true;
        self
    }

    pub(super) const fn with_attrs(mut self, attrs: AttrsFn) -> Self {
        self.attrs = Some(attrs);
        self
    }

    fn emit<'a>(
        &self,
        layer: Layer,
        tags: &Tags<'a>,
        geom: OsmGeomType,
        profile: Profile,
        out: &mut Hits<'a>,
    ) {
        if self.require_name && !has_name(tags) {
            return;
        }
        let rows = match self.rows_1_1 {
            Some(rows) if profile.is_1_1() => rows,
            _ => self.rows,
        };
        let matched = if self.any_value {
            first_tag_match(tags, rows)
        } else {
            first_value_match(tags, rows)
        };
        if let Some((kind, zoom)) = matched {
            let kind = self.refine.map_or(kind, |refine| refine(tags, kind));
            let mut attrs = smallvec![attr_kind_id(kind)];
            if self.require_name {
                attrs.extend(name_attrs(tags, profile));
            }
            if let Some(append) = self.attrs {
                append(tags, profile, &mut attrs);
            }
            let geom_expect = match self.shape {
                Shape::Point => layer.point_geom_expect(geom),
                Shape::Line => GeomExpect::Line,
                Shape::Polygon => GeomExpect::Polygon,
            };
            let matched = LayerMatch {
                layer,
                // The layer floor is also what the archive metadata
                // advertises, so it clamps row zooms shared with a layer
                // that starts lower (water labels reuse the water rows).
                min_zoom: zoom.unwrap_or(layer.min_zoom()).max(layer.min_zoom()),
                geom_expect,
                paint_rank: if layer.ranks_by_layer_tag() {
                    super::layer_tag_rank(tags.get(k!("layer")))
                } else {
                    0
                },
                attrs,
            };
            if self.way_area {
                out.push_pending(matched, AreaRule::WayArea);
            } else {
                out.push(matched);
            }
        }
    }
}

/// The first listed pair present anywhere in the element's tags wins. A run
/// of rows on a key the element lacks is skipped with one lookup, so a table
/// costs one lookup per key run, not one per row, on an element it misses.
pub(super) fn first_tag_match<T: Copy>(tags: &Tags<'_>, rows: &[TagRow<T>]) -> Option<T> {
    for group in rows.chunk_by(|a, b| a.0 == b.0) {
        let key = group[0].0;
        if !tags.has(key) {
            continue;
        }
        if let Some((_, _, result)) = group
            .iter()
            .find(|(_, value, _)| tags.has_value(key, value))
        {
            return Some(*result);
        }
    }
    None
}

/// The first tag for each key controls whether that key matches: one lookup
/// per run of rows on a key.
fn first_value_match<T: Copy>(tags: &Tags<'_>, rows: &[TagRow<T>]) -> Option<T> {
    for group in rows.chunk_by(|a, b| a.0 == b.0) {
        let Some(value) = tags.get(group[0].0) else {
            continue;
        };
        if let Some((_, _, result)) = group.iter().find(|(_, expected, _)| *expected == value) {
            return Some(*result);
        }
    }
    None
}
