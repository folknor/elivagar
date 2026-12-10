//! Shared Shortbread layer and match types.

#[cfg(test)]
use super::attrs::AttrKey;
use super::attrs::{Attr, AttrValue, FloatKey, attr_float};
#[cfg(test)]
use crate::tiling::MAX_ZOOM;
use smallvec::SmallVec;
use std::borrow::Cow;

/// MVT layer in the Shortbread schema.
/// The wire ID indexes layer arrays and must match the archived tile order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Layer {
    WaterPolygons = 0,
    WaterPolygonsLabels = 1,
    WaterLines = 2,
    WaterLinesLabels = 3,
    DamLines = 4,
    DamPolygons = 5,
    PierLines = 6,
    PierPolygons = 7,
    Boundaries = 8,
    BoundaryLabels = 9,
    PlaceLabels = 10,
    Land = 11,
    Sites = 12,
    Buildings = 13,
    Addresses = 14,
    Streets = 15,
    StreetPolygons = 16,
    StreetLabels = 17,
    StreetLabelsPoints = 18,
    StreetsPolygonsLabels = 19,
    Bridges = 20,
    Aerialways = 21,
    Ferries = 22,
    PublicTransport = 23,
    Pois = 24,
    Ocean = 25,
}

/// What geometry the MVT feature should carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GeomExpect {
    Point,
    Line,
    Polygon,
    PolygonCentroid,
    PolygonPointOnSurface,
}

/// Classification of the incoming OSM element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OsmGeomType {
    Node,
    OpenWay,
    ClosedWay,
    MultiPolygon,
}

/// How a layer places a point when its source geometry is an area.
/// `tests/fixtures/shortbread.yml` distinguishes water label centroids,
/// address centroids only for convex polygons, and point-on-surface for the
/// other polygon point layers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PolygonPointStrategy {
    Centroid,
    CentroidIfConvex,
    PointOnSurface,
}

impl PolygonPointStrategy {
    pub(super) const fn geom_expect(self) -> GeomExpect {
        match self {
            // The emitter reads this layer policy to distinguish unconditional
            // centroids from the convex-only policy sharing this dispatch arm.
            Self::Centroid | Self::CentroidIfConvex => GeomExpect::PolygonCentroid,
            Self::PointOnSurface => GeomExpect::PolygonPointOnSurface,
        }
    }
}

/// A finished layer match: every decision the profile makes is in it, and
/// emission reads only this. Matching yields [`Hits`], which become
/// `LayerMatch`es only through [`Hits::finish`].
/// SmallVec avoids heap allocation: most matches have 1-6 attrs (inline up to 8),
/// and most elements match 1-3 layers. Every profile layer's range ends at
/// `tiling::MAX_ZOOM`, so a match carries only where it starts.
///
/// A compact recipe representation (static per-row recipes, boolean flags,
/// output descriptors, an owned arena for relation strings) was refused on
/// a measured ceiling: at eea6bcc the Denmark hotpath (cell bc7b4ad0) puts
/// all of `match_way`, tag lookups included, at 2.49 s summed against about
/// 54 core-seconds of phase12 read, and recipes keep every lookup. Live
/// matches sit on worker stacks per element; only queued relations hold
/// them. Reopen only on a profile isolating match construction or moves
/// as a material share of read CPU.
pub(crate) struct LayerMatch<'a> {
    pub(crate) layer: Layer,
    pub(crate) min_zoom: u8,
    pub(crate) geom_expect: GeomExpect,
    /// The sort key's 16-bit rank. A bare `u16` on purpose: the only
    /// invariant it carries, that it is the rank `Layer::paint_rank_for`
    /// recovers from the match's own attributes (0 for unordered layers), is
    /// relational, and test builds assert it on every match instead. Layers
    /// ranked by hidden tags (the OSM `layer` tag: water_lines, streets,
    /// street_polygons) are exempt: the tag is not an attribute.
    pub(crate) paint_rank: u16,
    pub(crate) attrs: SmallVec<[Attr<'a>; 8]>,
}
// Inline in every `Hits` and in relation memory accounting.
const _: () = assert!(std::mem::size_of::<LayerMatch<'_>>() == 280);

impl LayerMatch<'_> {
    fn into_owned(self) -> LayerMatch<'static> {
        LayerMatch {
            layer: self.layer,
            min_zoom: self.min_zoom,
            geom_expect: self.geom_expect,
            paint_rank: self.paint_rank,
            attrs: self.attrs.into_iter().map(Attr::into_owned).collect(),
        }
    }
}

/// Supported administrative boundary levels, ordered from country to state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum AdminLevel {
    Country = 2,
    State = 4,
}

/// A profile rule that needs a measurement of the element's geometry.
#[derive(Clone, Copy, Debug)]
pub(super) enum AreaRule {
    /// Boundary labels add `way_area` and lower their zoom by area.
    BoundaryLabel(AdminLevel),
    /// Water polygons and their labels carry the element's `way_area` in
    /// square metres. Shortbread 1.0's text says "Mercator Projection"; the
    /// value is instead the true (spherical) area the boundary labels use,
    /// the kind of measure Planetiler's `feature.area('m2')` in the vendored
    /// sample schema computes, so one element carries one area whichever
    /// layer reads it.
    WayArea,
}

struct Hit<'a> {
    matched: LayerMatch<'a>,
    area_rule: Option<AreaRule>,
}

/// The provisional result of matching one element. Nothing here can be
/// emitted: [`Hits::finish`] applies every pending rule and yields the
/// finished matches. `'a` is the tag data the matches borrow.
pub(crate) struct Hits<'a>(SmallVec<[Hit<'a>; 4]>);

impl<'a> Hits<'a> {
    pub(super) fn new() -> Self {
        Self(SmallVec::new())
    }

    /// A match with no pending rule.
    pub(super) fn push(&mut self, matched: LayerMatch<'a>) {
        self.0.push(Hit {
            matched,
            area_rule: None,
        });
    }

    pub(super) fn push_pending(&mut self, matched: LayerMatch<'a>, rule: AreaRule) {
        self.0.push(Hit {
            matched,
            area_rule: Some(rule),
        });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether any match emits an assembled area as polygon fill, rather
    /// than one label point placed over it. Decided before the area is
    /// known: finishing a hit changes neither its layer nor its geometry.
    pub(crate) fn fills_polygon(&self) -> bool {
        self.0.iter().any(|hit| {
            hit.matched.geom_expect == GeomExpect::Polygon
                && hit.matched.layer.polygon_point_strategy().is_none()
        })
    }

    /// The same matches owning every string, for a relation whose matches
    /// outlive the PBF block their tags borrow from.
    pub(crate) fn into_owned(self) -> Hits<'static> {
        Hits(
            self.0
                .into_iter()
                .map(|hit| Hit {
                    matched: hit.matched.into_owned(),
                    area_rule: hit.area_rule,
                })
                .collect(),
        )
    }

    /// Bytes reserved by match-owned heap allocations.
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = 0;
        if self.0.spilled() {
            bytes += self.0.capacity() * std::mem::size_of::<Hit>();
        }
        for hit in &self.0 {
            let attrs = &hit.matched.attrs;
            if attrs.spilled() {
                bytes += attrs.capacity() * std::mem::size_of::<Attr>();
            }
            for attr in attrs {
                if let AttrValue::Str(Cow::Owned(value)) = attr.value() {
                    bytes += value.capacity();
                }
            }
        }
        bytes
    }

    /// Apply a closed way's own `area` tag, the rule Planetiler's OSM reader
    /// applies. Closed means the first and last refs are one node, whether
    /// or not the way has the points to be a ring: a closed way is both a line and an area unless `area=yes`
    /// forbids the line reading or `area=no` forbids the area reading
    /// (fills and every point placed from the area). The boundaries layer is
    /// left alone: its lines come only from parent boundary relations, and
    /// a member keeps the relation's line even when it is tagged `area=yes`
    /// (shortbread-tilemaker's outcome; Planetiler drops it).
    pub(super) fn apply_closed_way_area_tag(&mut self, area: Option<&str>) {
        match area {
            Some("yes") => self.0.retain(|hit| {
                hit.matched.layer == Layer::Boundaries
                    || hit.matched.geom_expect != GeomExpect::Line
            }),
            Some("no") => self
                .0
                .retain(|hit| hit.matched.geom_expect == GeomExpect::Line),
            _ => {}
        }
    }

    /// Finish every match. `area_m2` is the element's true area in square
    /// metres (`geometry::polygon::area_sq_meters` over the source rings),
    /// called at most once and only when a match needs it.
    ///
    /// This collects a second vector: one move of up to four inline
    /// matches, plus a fresh allocation only for an element with five or
    /// more hits. Finishing in place behind a private finished wrapper over
    /// the same storage would keep the pending rule attached through the
    /// `retain`s and keep emission typed to finished matches; it was not
    /// built because no profile isolates this move. Take that shape if one
    /// does.
    pub(crate) fn finish(self, area_m2: impl FnOnce() -> f64) -> SmallVec<[LayerMatch<'a>; 4]> {
        let mut area_m2 = Some(area_m2);
        let mut area = None;
        self.0
            .into_iter()
            .map(|hit| {
                let mut matched = hit.matched;
                if let Some(rule) = hit.area_rule {
                    let area = *area.get_or_insert_with(|| {
                        (area_m2.take().expect("area is measured at most once"))()
                    });
                    match rule {
                        AreaRule::BoundaryLabel(level) => {
                            finish_boundary_label(&mut matched, level, area);
                        }
                        AreaRule::WayArea => {
                            matched.attrs.push(attr_float(FloatKey::WayArea, area));
                        }
                    }
                }
                #[cfg(test)]
                check_declared_keys(&matched, None);
                matched
            })
            .collect()
    }

    /// Finish an element that has no area (a node or an open way). Only
    /// area-accepting layers carry area rules, so none is pending.
    pub(crate) fn finish_without_area(self) -> SmallVec<[LayerMatch<'a>; 4]> {
        self.finish(|| unreachable!("an area rule matched an element without area"))
    }

    /// Finish an element that is a line only: a closed way winding the
    /// world, which has no interior. Every hit with a pending area rule or a
    /// geometry other than a line is dropped; returns the kept matches and
    /// how many were dropped.
    pub(crate) fn finish_line_only(mut self) -> (SmallVec<[LayerMatch<'a>; 4]>, u64) {
        let before = self.0.len();
        self.0
            .retain(|hit| hit.area_rule.is_none() && hit.matched.geom_expect == GeomExpect::Line);
        let dropped = u64::try_from(before - self.0.len()).expect("hit count fits u64");
        (self.finish_without_area(), dropped)
    }
}

/// Apply the boundary label attributes and zoom policy that depend on area.
fn finish_boundary_label(matched: &mut LayerMatch<'_>, level: AdminLevel, area_m2: f64) {
    let hectares = area_m2 / 10_000.0;
    matched.attrs.push(attr_float(FloatKey::WayArea, hectares));

    let area_km2 = area_m2 / 1e6;
    let is_country = level == AdminLevel::Country;
    if is_country && area_km2 >= 2_000_000.0 {
        matched.min_zoom = 2;
    } else if area_km2 >= 700_000.0 {
        matched.min_zoom = 3;
    } else if area_km2 >= 100_000.0 {
        matched.min_zoom = 4;
    }
}

/// Test matches built by hand carry no pending rule.
#[cfg(test)]
impl<'a> FromIterator<LayerMatch<'a>> for Hits<'a> {
    fn from_iter<I: IntoIterator<Item = LayerMatch<'a>>>(iter: I) -> Self {
        let mut hits = Self::new();
        for matched in iter {
            hits.push(matched);
        }
        hits
    }
}

impl<'a> Hits<'a> {
    #[cfg(test)]
    pub(super) fn check_matches(&self, geom_type: OsmGeomType, profile: super::Profile) {
        for hit in &self.0 {
            check_match(&hit.matched, geom_type, profile);
        }
    }

    /// The matches as matched, with pending rules dropped: what the profile
    /// decided before any measurement.
    #[cfg(test)]
    pub(crate) fn into_provisional(self) -> SmallVec<[LayerMatch<'a>; 4]> {
        self.0.into_iter().map(|hit| hit.matched).collect()
    }
}

/// The paint attributes decoded from one feature of an ordered layer.
#[derive(Clone, Copy)]
pub(crate) struct RankAttributes<'a> {
    /// The feature's `kind` string.
    pub kind: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RankError {
    /// The land feature's kind is not a `LandKind`.
    UnknownLandKind,
}

/// Every key is declared by the layer under `profile`, or, where the
/// profile is not known (finishing), under some profile.
#[cfg(test)]
fn check_declared_keys(matched: &LayerMatch<'_>, profile: Option<super::Profile>) {
    for attr in &matched.attrs {
        let declared = match profile {
            Some(profile) => matched.layer.allowed_keys(profile).contains(&attr.key()),
            None => super::Profile::ALL
                .iter()
                .any(|&p| matched.layer.allowed_keys(p).contains(&attr.key())),
        };
        assert!(
            declared,
            "{} undeclared key {}",
            matched.layer.name(),
            attr.key().name()
        );
    }
}

/// Profile invariants every match holds, asserted on every test match.
#[cfg(test)]
fn check_match(matched: &LayerMatch<'_>, geom_type: OsmGeomType, profile: super::Profile) {
    let name = matched.layer.name();
    assert!(
        matched.layer.accepts(geom_type),
        "{name} emitted for unsupported OSM geometry {geom_type:?}"
    );
    assert!(
        matched.min_zoom >= matched.layer.min_zoom(),
        "{name} emitted at z{} below its layer floor z{}",
        matched.min_zoom,
        matched.layer.min_zoom(),
    );
    check_declared_keys(matched, Some(profile));
    for attr in &matched.attrs {
        assert!(
            attr.min_zoom() <= MAX_ZOOM,
            "{name} attribute {} starts past z{MAX_ZOOM}",
            attr.key().name()
        );
    }
    // The rank a match carries is the rank verify recovers from its
    // attributes: ordered layers through their kind methods, others 0.
    // A layer ranked by hidden tags (the OSM `layer` tag) has no attribute
    // to recover it from; its rank is pinned by the matcher and the
    // source-to-wire tests.
    if matched.layer.ranks_by_hidden_tags() {
        return;
    }
    let kind = matched
        .attrs
        .iter()
        .find(|a| a.key() == AttrKey::Kind)
        .and_then(|a| a.value().as_str())
        .unwrap_or("");
    let recovered = matched
        .layer
        .paint_rank_for(&RankAttributes { kind })
        .unwrap_or_else(|e| panic!("{name} rank is unrecoverable: {e:?}"));
    assert_eq!(
        matched.paint_rank,
        u16::from(recovered.unwrap_or(0)),
        "{name} paint rank differs from its attributes"
    );
}

#[cfg(test)]
#[test]
fn finishing_line_only_drops_interior_matches_without_measuring() {
    let matched = |layer, geom_expect| LayerMatch {
        layer,
        min_zoom: 0,
        geom_expect,
        paint_rank: 0,
        attrs: SmallVec::new(),
    };
    let mut hits = Hits::new();
    hits.push(matched(Layer::Boundaries, GeomExpect::Line));
    hits.push(matched(Layer::WaterPolygons, GeomExpect::Polygon));
    hits.push_pending(
        matched(Layer::BoundaryLabels, GeomExpect::PolygonPointOnSurface),
        AreaRule::BoundaryLabel(AdminLevel::Country),
    );
    let (kept, dropped) = hits.finish_line_only();
    assert_eq!(dropped, 2);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].layer, Layer::Boundaries);
}

#[cfg(test)]
#[test]
fn hits_heap_bytes_counts_owned_capacity() {
    let mut hits = Hits::new();
    hits.push(LayerMatch {
        layer: Layer::WaterPolygonsLabels,
        min_zoom: 0,
        geom_expect: GeomExpect::PolygonPointOnSurface,
        paint_rank: 0,
        attrs: smallvec::smallvec![Attr::for_test(
            "name",
            AttrValue::Str(Cow::Borrowed("lake")),
            0,
        )],
    });
    assert_eq!(hits.heap_bytes(), 0);

    let mut name = String::with_capacity(64);
    name.push_str("lake");
    let string_bytes = name.capacity();
    hits.0[0].matched.attrs[0] = Attr::for_test("name", AttrValue::Str(Cow::Owned(name)), 0);
    assert_eq!(hits.heap_bytes(), string_bytes);

    hits.0.reserve(4);
    let hit_bytes = hits.0.capacity() * std::mem::size_of::<Hit>();
    assert_eq!(hits.heap_bytes(), string_bytes + hit_bytes);

    let attrs = &mut hits.0[0].matched.attrs;
    attrs.reserve(8);
    let attr_bytes = attrs.capacity() * std::mem::size_of::<Attr>();
    assert_eq!(hits.heap_bytes(), string_bytes + hit_bytes + attr_bytes);
}
