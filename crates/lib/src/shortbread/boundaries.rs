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

    pub(crate) fn from_relation(tags: &Tags<'_>) -> Option<Self> {
        let meta = Self {
            min_admin_level: boundary_level(tags),
            disputed: disputes_its_members(tags),
        };
        (meta.min_admin_level.is_some() || meta.disputed).then_some(meta)
    }
}

/// Shortbread 1.0: a member of a `boundary=disputed` relation whose
/// `admin_level` is unset or between 2 and 4 is disputed. A present value
/// parses by the strict policy of [`AdminLevel::parse`], so an empty value or
/// a list such as `2;4` disqualifies the relation.
fn disputes_its_members(tags: &Tags<'_>) -> bool {
    tags.has_value(k!("boundary"), "disputed")
        && tags.get(k!("admin_level")).is_none_or(|raw| {
            raw.parse::<u8>()
                .is_ok_and(|level| (2..=4).contains(&level))
        })
}

fn boundary_level(tags: &Tags<'_>) -> Option<AdminLevel> {
    if !tags.has_value(k!("boundary"), "administrative") {
        return None;
    }
    AdminLevel::parse(tags.get(k!("admin_level"))?)
}

pub(crate) fn boundary_line<'a>(
    tags: &Tags<'a>,
    relation: Option<BoundaryMeta>,
) -> Option<LayerMatch<'a>> {
    let mut meta = relation.unwrap_or_default();
    meta.fold_relation(BoundaryMeta {
        min_admin_level: boundary_level(tags),
        disputed: tags.has_value(k!("disputed"), "yes"),
    });
    line_for(tags, meta)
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

/// The boundaries layer for a way. `relation` is what the way's parent
/// boundary relations folded onto it, resolved together with its own tags,
/// so a member way with no admin tags of its own still matches.
///
/// `own_line` is false for a way tagged `area=yes` whose first and last
/// refs are one node, however few points it has, which may not be
/// read as a line on its own account: only its parent relations' levels
/// draw it, while edge properties such as `maritime` and its own
/// `disputed=yes` still come from the way.
pub(super) fn match_boundaries_line<'a>(
    tags: &Tags<'a>,
    relation: Option<BoundaryMeta>,
    own_line: bool,
    out: &mut Hits<'a>,
) {
    let matched = if own_line {
        boundary_line(tags, relation)
    } else {
        relation.and_then(|mut meta| {
            meta.disputed |= tags.has_value(k!("disputed"), "yes");
            line_for(tags, meta)
        })
    };
    if let Some(matched) = matched {
        out.push(matched);
    }
}

pub(super) fn match_boundary_labels<'a>(tags: &Tags<'a>, out: &mut Hits<'a>) {
    if let Some(admin_level) = boundary_level(tags) {
        let mut attrs = smallvec![attr_int(IntKey::AdminLevel, i64::from(admin_level as u8))];
        attrs.extend(name_attrs(tags));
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
            let pairs = [("boundary", "administrative"), ("admin_level", raw)];
            let tags = Tags::new(&pairs);
            assert_eq!(boundary_level(&tags), expected);
            assert_eq!(
                BoundaryMeta::from_relation(&tags).and_then(|m| m.min_admin_level),
                expected
            );
            assert_eq!(
                boundary_line(&tags, None).map(|m| m.min_zoom),
                expected.map(AdminLevel::min_zoom)
            );
        }
    }

    #[test]
    fn disputed_relations_count_only_unset_or_levels_two_to_four() {
        let unset = [("boundary", "disputed")];
        assert!(disputes_its_members(&Tags::new(&unset)));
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
            let pairs = [("boundary", "disputed"), ("admin_level", raw)];
            let tags = Tags::new(&pairs);
            assert_eq!(disputes_its_members(&tags), disputed, "admin_level={raw:?}");
            assert_eq!(BoundaryMeta::from_relation(&tags).is_some(), disputed);
        }
        let administrative = [("boundary", "administrative"), ("admin_level", "3")];
        assert!(!disputes_its_members(&Tags::new(&administrative)));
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
        match_boundaries_line(&tags, relation, false, &mut hits);
        let hits = hits.into_provisional();
        let line = hits.first().expect("the relation draws the line");
        assert!(
            line.attrs
                .iter()
                .any(|a| *a == attr_bool(BoolKey::Disputed, true))
        );
    }
}
