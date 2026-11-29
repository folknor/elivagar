//! Within-layer paint order. The rule - which layers are ordered and each
//! kind's rank - is the Shortbread profile's
//! (`Layer::has_recoverable_paint_order`, `Layer::paint_rank_for`); this
//! module only reads the rank attributes off the wire, which is why the
//! attribute extraction stays here rather than coupling `shortbread/` to MVT
//! value messages. `water_lines`, `streets` and `street_polygons` are
//! ordered by the OSM `layer` tag (streets elevation-major, the tag
//! dominating class), which is not an output attribute, so their order is
//! not checkable here and they pass like unordered layers: any decrease in
//! the visible attributes could be a hidden layer step.

use super::finding::{Finding, PaintOrderError};
use super::tile::{CheckedFeature, CheckedLayer};
use crate::mvt::message::ValueMessage;
use crate::shortbread::{Layer, RankAttributes, RankError};

/// Ranks never decrease in wire order; the first violation, or the first
/// feature whose rank cannot be recovered. Unordered layers pass.
pub(super) fn check_layer(layer: &CheckedLayer<'_>) -> Result<(), Finding> {
    let Some(rank_layer) =
        Layer::from_name(layer.message.name).filter(|l| l.has_recoverable_paint_order())
    else {
        return Ok(());
    };
    let mut previous = None;
    for (feature_idx, feature) in layer.features.iter().enumerate() {
        let finding = |cause| Finding::PaintOrder {
            layer: layer.message.name.to_string(),
            feature: feature_idx,
            cause,
        };
        let kind = paint_kind(layer, feature)
            .map_err(finding)?
            .ok_or_else(|| finding(PaintOrderError::MissingKind))?;
        let rank = match rank_layer.paint_rank_for(&RankAttributes { kind }) {
            Ok(Some(rank)) => rank,
            Ok(None) => unreachable!("layer was filtered to ordered layers"),
            Err(RankError::UnknownLandKind) => {
                return Err(finding(PaintOrderError::UnknownLandKind(kind.to_string())));
            }
        };
        if let Some(previous) = previous
            && rank < previous
        {
            return Err(finding(PaintOrderError::DecreasingRank { rank, previous }));
        }
        previous = Some(rank);
    }
    Ok(())
}

/// A layer the profile sorts by a numeric attribute (`Layer::descending_by`)
/// carries that attribute exactly once on every feature, as a number, and
/// never increasing in wire order; the first violation.
pub(super) fn check_descending(layer: &CheckedLayer<'_>) -> Result<(), Finding> {
    let Some(key) = Layer::from_name(layer.message.name).and_then(Layer::descending_by) else {
        return Ok(());
    };
    let name = key.name();
    let mut previous: Option<WireNumber> = None;
    for (feature_idx, feature) in layer.features.iter().enumerate() {
        let finding = |cause| Finding::PaintOrder {
            layer: layer.message.name.to_string(),
            feature: feature_idx,
            cause,
        };
        let mut found = None;
        for &(key_idx, value_idx) in &feature.tags {
            if layer.message.keys[key_idx] != name {
                continue;
            }
            let number = WireNumber::read(layer.values[value_idx]).ok_or_else(|| {
                finding(PaintOrderError::WrongAttributeType {
                    attribute: name.to_string(),
                    expected: "number",
                })
            })?;
            if found.replace(number).is_some() {
                return Err(finding(PaintOrderError::DuplicateAttribute(
                    name.to_string(),
                )));
            }
        }
        let value =
            found.ok_or_else(|| finding(PaintOrderError::MissingAttribute(name.to_string())))?;
        if let Some(previous) = previous
            && value.exceeds(previous)
        {
            return Err(finding(PaintOrderError::IncreasingValue {
                attribute: name.to_string(),
                value: value.to_string(),
                previous: previous.to_string(),
            }));
        }
        previous = Some(value);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum WireNumber {
    Int(i128),
    Float(f64),
}

impl WireNumber {
    #[allow(clippy::cast_possible_wrap)]
    fn read(value: ValueMessage<'_>) -> Option<Self> {
        Some(match value {
            ValueMessage::Int(v) => Self::Int(i128::from(v as i64)),
            ValueMessage::UInt(v) => Self::Int(i128::from(v)),
            ValueMessage::SInt(v) => Self::Int(i128::from((v >> 1) as i64 ^ -((v & 1) as i64))),
            ValueMessage::Float(bits) => Self::Float(f64::from(f32::from_bits(bits))),
            ValueMessage::Double(bits) => Self::Float(f64::from_bits(bits)),
            ValueMessage::String(_) | ValueMessage::Bool(_) => return None,
        })
    }

    /// Strictly greater, the two zeros equal; a NaN exceeds nothing and is
    /// exceeded by nothing.
    #[allow(clippy::cast_precision_loss)]
    fn exceeds(self, other: Self) -> bool {
        let float = |n| match n {
            Self::Int(v) => v as f64,
            Self::Float(v) => v,
        };
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a > b,
            (a, b) => float(a) > float(b),
        }
    }
}

impl std::fmt::Display for WireNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Int(v) => v.fmt(f),
            Self::Float(v) => v.fmt(f),
        }
    }
}

/// The `kind` attribute of one feature, the only paint-rank attribute;
/// `parse_checked_tile` has already bounds-checked every tag index.
fn paint_kind<'a>(
    layer: &CheckedLayer<'a>,
    feature: &CheckedFeature<'a>,
) -> Result<Option<&'a str>, PaintOrderError> {
    let mut found = None;
    for &(key_idx, value_idx) in &feature.tags {
        if layer.message.keys[key_idx] != "kind" {
            continue;
        }
        match layer.values[value_idx] {
            ValueMessage::String(kind) if found.replace(kind).is_none() => {}
            ValueMessage::String(_) => {
                return Err(PaintOrderError::DuplicateAttribute("kind".to_string()));
            }
            _ => {
                return Err(PaintOrderError::WrongAttributeType {
                    attribute: "kind".to_string(),
                    expected: "string",
                });
            }
        }
    }
    Ok(found)
}
