// Boundary line and label matching for the Shortbread schema.

use super::attrs::{BoolKey, IntKey, attr_bool, attr_int, name_attrs};
use super::tags::{Tags, k};
pub(crate) use super::types::AdminLevel;
use super::types::{AreaRule, GeomExpect, Hits, Layer, LayerMatch};
use smallvec::smallvec;

// ---------------------------------------------------------------------------
// Boundaries
// ---------------------------------------------------------------------------

impl AdminLevel {
    /// Administrative levels are categorical codes, not locale-formatted counts.
    /// Keep the strict prescan policy for both relations and standalone ways.
    fn parse(raw: &str) -> Option<Self> {
        match raw.parse::<u8>().ok()? {
            2 => Some(Self::Country),
            4 => Some(Self::State),
            _ => None,
        }
    }

    const fn min_zoom(self) -> u8 {
        match self {
            Self::Country => 0,
            Self::State => 7,
        }
    }
}

/// Relation-derived properties folded onto a member way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BoundaryMeta {
    pub(crate) min_admin_level: Option<AdminLevel>,
    pub(crate) disputed: bool,
}

impl BoundaryMeta {
    pub(crate) fn fold_relation(&mut self, relation: Self) {
        self.min_admin_level = match (self.min_admin_level, relation.min_admin_level) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.disputed |= relation.disputed;
    }

    /// What one relation contributes to its member ways. Only a
    /// `type=boundary` relation contributes, on both the administrative and
    /// the disputed side: the 1.0 text names neither a type nor its absence,
    /// and both reference generators (planetiler-shortbread and
    /// shortbread-tilemaker 1.0) gate both sides on it, as the 1.1 text
    /// later states.
    pub(crate) fn from_relation(tags: &Tags<'_>, profile: super::Profile) -> Option<Self> {
        if !tags.has_value(k!("type"), "boundary") {
            return None;
        }
        let meta = Self {
            min_admin_level: boundary_level(tags),
            disputed: disputes_its_members(tags, profile),
        };
        (meta.min_admin_level.is_some() || meta.disputed).then_some(meta)
    }
}

/// A member of a `boundary=disputed` relation is disputed when the
/// relation's `admin_level` is unset or, in Shortbread 1.0, between 2 and 4;
/// 1.1 narrows that to 2 or 4. A present value parses by the strict policy of
/// [`AdminLevel::parse`], so an empty value or a list such as `2;4`
/// disqualifies the relation under both.
fn disputes_its_members(tags: &Tags<'_>, profile: super::Profile) -> bool {
    tags.has_value(k!("boundary"), "disputed")
        && tags.get(k!("admin_level")).is_none_or(|raw| {
            raw.parse::<u8>().is_ok_and(|level| {
                if profile.is_1_1() {
                    level == 2 || level == 4
                } else {
                    (2..=4).contains(&level)
                }
            })
        })
}

fn boundary_level(tags: &Tags<'_>) -> Option<AdminLevel> {
    if !tags.has_value(k!("boundary"), "administrative") {
        return None;
    }
    AdminLevel::parse(tags.get(k!("admin_level"))?)
}

fn line_for<'a>(tags: &Tags<'a>, meta: BoundaryMeta) -> Option<LayerMatch<'a>> {
    let level = meta.min_admin_level?;
    Some(LayerMatch {
        layer: Layer::Boundaries,
        min_zoom: level.min_zoom(),
        geom_expect: GeomExpect::Line,
        paint_rank: 0,
        attrs: smallvec![
            attr_int(IntKey::AdminLevel, i64::from(level as u8)),
            attr_bool(
                BoolKey::Maritime,
                tags.has_value(k!("maritime"), "yes") || tags.has_value(k!("natural"), "coastline")
            ),
            attr_bool(BoolKey::Disputed, meta.disputed),
        ],
    })
}

/// The boundaries layer for a way. Lines come only from parent boundary
/// relations: `relation` is what they folded onto the way, and its level
/// decides whether and from which zoom it draws. A way's own
/// `boundary=administrative` and `admin_level` draw nothing, as in both
/// reference generators (the 1.0 text describes the level as that of the
/// boundary the line belongs to; the 1.1 text states it outright). The way
/// contributes only edge properties: `maritime` and its own `disputed=yes`.
/// An `area=yes` member keeps its relation's line; see
/// `Hits::apply_closed_way_area_tag`.
pub(super) fn match_boundaries_line<'a>(
    tags: &Tags<'a>,
    relation: Option<BoundaryMeta>,
    out: &mut Hits<'a>,
) {
    let matched = relation.and_then(|mut meta| {
        meta.disputed |= tags.has_value(k!("disputed"), "yes");
        line_for(tags, meta)
    });
    if let Some(matched) = matched {
        out.push(matched);
    }
}

pub(super) fn match_boundary_labels<'a>(
    tags: &Tags<'a>,
    profile: super::Profile,
    out: &mut Hits<'a>,
) {
    if let Some(admin_level) = boundary_level(tags) {
        let mut attrs = smallvec![attr_int(IntKey::AdminLevel, i64::from(admin_level as u8))];
        attrs.extend(name_attrs(tags, profile));
        // Default min_zoom is 5; the area rule applies the area overrides
        // once the emitter has measured the polygon.
        out.push_pending(
            LayerMatch {
                layer: Layer::BoundaryLabels,
                min_zoom: 5,
                geom_expect: Layer::BoundaryLabels.polygon_point_geom_expect(),
                paint_rank: 0,
                attrs,
            },
            AreaRule::BoundaryLabel(admin_level),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_levels_use_the_same_strict_policy_for_ways_and_relations() {
        for (raw, expected) in [
            ("2", Some(AdminLevel::Country)),
            ("4", Some(AdminLevel::State)),
            ("02", Some(AdminLevel::Country)),
            ("+2", Some(AdminLevel::Country)),
            ("0,2", None),
            (" 2", None),
            ("2 ", None),
            ("6", None),
            ("256", None),
        ] {
            let pairs = [
                ("type", "boundary"),
                ("boundary", "administrative"),
                ("admin_level", raw),
            ];
            let tags = Tags::new(&pairs);
            assert_eq!(boundary_level(&tags), expected);
            assert_eq!(
                BoundaryMeta::from_relation(&tags, super::super::Profile::Shortbread1_0)
                    .and_then(|m| m.min_admin_level),
                expected
            );
        }
    }

    #[test]
    fn only_type_boundary_relations_contribute() {
        for pairs in [
            &[("boundary", "administrative"), ("admin_level", "2")][..],
            &[
                ("type", "multipolygon"),
                ("boundary", "administrative"),
                ("admin_level", "2"),
            ],
            &[("boundary", "disputed")],
            &[("type", "multipolygon"), ("boundary", "disputed")],
        ] {
            assert_eq!(
                BoundaryMeta::from_relation(
                    &Tags::new(pairs),
                    super::super::Profile::Shortbread1_0
                ),
                None,
                "{pairs:?}"
            );
        }
    }

    #[test]
    fn a_way_own_admin_tags_draw_no_line() {
        let pairs = [
            ("boundary", "administrative"),
            ("admin_level", "2"),
            ("disputed", "yes"),
        ];
        let tags = Tags::new(&pairs);
        let mut hits = Hits::new();
        match_boundaries_line(&tags, None, &mut hits);
        assert!(hits.into_provisional().is_empty());
        // Its own level does not lower the relation's either.
        let relation = Some(BoundaryMeta {
            min_admin_level: Some(AdminLevel::State),
            disputed: false,
        });
        let mut hits = Hits::new();
        match_boundaries_line(&tags, relation, &mut hits);
        let hits = hits.into_provisional();
        let line = hits.first().expect("the relation draws the line");
        assert_eq!(line.min_zoom, AdminLevel::State.min_zoom());
    }

    #[test]
    fn disputed_relations_count_only_unset_or_levels_two_to_four() {
        let unset = [("boundary", "disputed")];
        assert!(disputes_its_members(
            &Tags::new(&unset),
            super::super::Profile::Shortbread1_0
        ));
        for (raw, disputed) in [
            ("2", true),
            ("3", true),
            ("4", true),
            ("02", true),
            ("1", false),
            ("5", false),
            ("", false),
            ("2;4", false),
            ("2.0", false),
        ] {
            let pairs = [
                ("type", "boundary"),
                ("boundary", "disputed"),
                ("admin_level", raw),
            ];
            let tags = Tags::new(&pairs);
            assert_eq!(
                disputes_its_members(&tags, super::super::Profile::Shortbread1_0),
                disputed,
                "admin_level={raw:?}"
            );
            assert_eq!(
                BoundaryMeta::from_relation(&tags, super::super::Profile::Shortbread1_0).is_some(),
                disputed
            );
        }
        let administrative = [("boundary", "administrative"), ("admin_level", "3")];
        assert!(!disputes_its_members(
            &Tags::new(&[("boundary", "disputed"), ("admin_level", "3")]),
            super::super::Profile::Shortbread1_1
        ));
        for level in ["2", "4"] {
            assert!(disputes_its_members(
                &Tags::new(&[("boundary", "disputed"), ("admin_level", level)]),
                super::super::Profile::Shortbread1_1
            ));
        }
        assert!(disputes_its_members(
            &Tags::new(&unset),
            super::super::Profile::Shortbread1_1
        ));
        assert!(!disputes_its_members(
            &Tags::new(&administrative),
            super::super::Profile::Shortbread1_0
        ));
    }

    #[test]
    fn a_relation_drawn_line_keeps_the_way_own_dispute() {
        let relation = Some(BoundaryMeta {
            min_admin_level: Some(AdminLevel::Country),
            disputed: false,
        });
        let pairs = [("disputed", "yes"), ("area", "yes")];
        let tags = Tags::new(&pairs);
        let mut hits = Hits::new();
        match_boundaries_line(&tags, relation, &mut hits);
        let hits = hits.into_provisional();
        let line = hits.first().expect("the relation draws the line");
        assert!(
            line.attrs
                .iter()
                .any(|a| *a == attr_bool(BoolKey::Disputed, true))
        );
    }
}
