// Place label matching for the Shortbread schema.

use super::attrs::{IntKey, attr_int, attr_kind, name_attrs};
use super::tags::{Tags, k};
use super::types::{GeomExpect, Hits, Layer, LayerMatch};
use super::{has_name, parse_i64};
use smallvec::smallvec;

wire_kinds! {
    /// `kind` of place_labels. `capital` and `state_capital` replace the
    /// place kind of a capital city, town, village or hamlet.
    pub(super) enum PlaceKind {
        Capital = "capital",
        StateCapital = "state_capital",
        City = "city",
        Town = "town",
        Village = "village",
        Hamlet = "hamlet",
        Suburb = "suburb",
        Quarter = "quarter",
        Neighbourhood = "neighbourhood",
        IsolatedDwelling = "isolated_dwelling",
        Farm = "farm",
        Island = "island",
        Locality = "locality",
    }
}

pub(super) fn match_place_labels<'a>(tags: &Tags<'a>, profile: super::Profile, out: &mut Hits<'a>) {
    if !has_name(tags) {
        return;
    }
    let place = match tags.get(k!("place")) {
        Some(v) => v,
        None => return,
    };
    if let Some((kind, min_zoom, pop_default)) = place_label_info(tags, place) {
        let mut attrs = smallvec![attr_kind(kind)];
        attrs.extend(name_attrs(tags, profile));
        let population = tags
            .get(k!("population"))
            .and_then(parse_i64)
            .unwrap_or(pop_default);
        attrs.push(attr_int(IntKey::Population, population));
        out.push(LayerMatch {
            layer: Layer::PlaceLabels,
            min_zoom,
            geom_expect: GeomExpect::Point,
            paint_rank: 0,
            attrs,
        });
    }
}

/// Returns (kind, min_zoom, population_default) for a place label.
fn place_label_info(tags: &Tags<'_>, place: &str) -> Option<(PlaceKind, u8, i64)> {
    use PlaceKind as K;
    // Capital detection.
    // NOTE: OSM also uses capital=2 for national capitals (admin_level=2),
    // but neither Planetiler nor Tilemaker handle it - consistent gap across
    // all Shortbread implementations. Rarely used in practice (capital=yes
    // is the standard tagging for national capitals).
    let is_capital = tags.has_value(k!("capital"), "yes");
    let is_state_capital = tags.has_value(k!("capital"), "4");

    // Shortbread 1.0 gives city, town, village and hamlet alike kind
    // `capital` with capital=yes and `state_capital` with capital=4, both
    // from z4; the place keeps only its population default. `yes` wins
    // when a malformed input carries both values.
    let (kind, zoom, population) = match place {
        "city" => (K::City, 6, 100_000),
        "town" => (K::Town, 7, 5_000),
        "village" => (K::Village, 10, 100),
        "hamlet" => (K::Hamlet, 10, 50),
        "suburb" => return Some((K::Suburb, 10, 1_000)),
        "quarter" => return Some((K::Quarter, 10, 500)),
        "neighbourhood" => return Some((K::Neighbourhood, 10, 100)),
        "isolated_dwelling" => return Some((K::IsolatedDwelling, 10, 5)),
        "farm" => return Some((K::Farm, 10, 5)),
        "island" => return Some((K::Island, 10, 0)),
        "locality" => return Some((K::Locality, 10, 0)),
        _ => return None,
    };
    if is_capital {
        Some((K::Capital, 4, population))
    } else if is_state_capital {
        Some((K::StateCapital, 4, population))
    } else {
        Some((kind, zoom, population))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capitals_of_every_settlement_place_take_the_capital_kind_and_z4() {
        for (place, population) in [
            ("city", 100_000),
            ("town", 5_000),
            ("village", 100),
            ("hamlet", 50),
        ] {
            for (value, kind) in [("yes", PlaceKind::Capital), ("4", PlaceKind::StateCapital)] {
                let pairs = [("place", place), ("capital", value)];
                let tags = Tags::new(&pairs);
                assert_eq!(
                    place_label_info(&tags, place),
                    Some((kind, 4, population)),
                    "{place} capital={value}"
                );
            }
        }
        let suburb = Tags::new(&[("place", "suburb"), ("capital", "4")]);
        assert_eq!(
            place_label_info(&suburb, "suburb"),
            Some((PlaceKind::Suburb, 10, 1_000))
        );
    }
}
