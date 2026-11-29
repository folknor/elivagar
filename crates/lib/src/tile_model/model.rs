//! Borrowed tile layers in first-record placement order.

use std::ops::Range;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::geometry::line_merge::{
    LineMergeBuffers, LinePart, MAX_LINE_VERTICES, merge_line_parts, segment_piece_ranges,
};
use crate::geometry::tile_geom::{GeomKind, GeomView, LineEnds, TileGeomBuf};
use crate::shortbread::{AttrKey, Layer};
use crate::tiling::MAX_ZOOM;
use crate::wire_format::{FeatureRecord, RecordAttrs, RecordDecodeError, RecordValue};

type GroupId = u32;
type Tag = (AttrKey, u32);
type TupleKey = SmallVec<[Tag; 6]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ModelValue<'r> {
    Str(&'r str),
    Int(i64),
    Bool(bool),
    FloatBits(u64),
}

impl<'r> From<RecordValue<'r>> for ModelValue<'r> {
    fn from(value: RecordValue<'r>) -> Self {
        match value {
            RecordValue::String(value) => Self::Str(value),
            RecordValue::Int(value) => Self::Int(value),
            RecordValue::Bool(value) => Self::Bool(value),
            RecordValue::Float(value) => Self::FloatBits(value.to_bits()),
        }
    }
}

struct AttrGroups<'r> {
    tuples: SmallVec<[Range<u32>; 2]>,
    attrs: TupleKey,
    // Interned value indices encode decoded equality, including string content
    // and the bits of floating point attributes.
    index: FxHashMap<TupleKey, GroupId>,
    by_bytes: FxHashMap<&'r [u8], GroupId>,
    values: SmallVec<[ModelValue<'r>; 6]>,
    value_index: FxHashMap<ModelValue<'r>, u32>,
    present: [bool; AttrKey::ALL.len()],
}

impl Default for AttrGroups<'_> {
    fn default() -> Self {
        Self {
            tuples: SmallVec::new(),
            attrs: SmallVec::new(),
            index: FxHashMap::default(),
            by_bytes: FxHashMap::default(),
            values: SmallVec::new(),
            value_index: FxHashMap::default(),
            present: [false; AttrKey::ALL.len()],
        }
    }
}

impl<'r> AttrGroups<'r> {
    fn intern(&mut self, attrs: RecordAttrs<'r>) -> Result<GroupId, RecordDecodeError> {
        let bytes = attrs.bytes();
        if let Some(&group) = self.by_bytes.get(bytes) {
            return Ok(group);
        }

        let mut tags = TupleKey::with_capacity(attrs.count());
        attrs.try_for_each(|key, value| {
            let value = ModelValue::from(value);
            let index = *self.value_index.entry(value).or_insert_with(|| {
                let index = model_index(self.values.len());
                self.values.push(value);
                index
            });
            self.present[key as usize] = true;
            tags.push((key, index));
        })?;

        let group = *self.index.entry(tags).or_insert_with_key(|tags| {
            let group = model_index(self.tuples.len());
            let start = model_index(self.attrs.len());
            self.attrs.extend_from_slice(tags);
            self.tuples.push(start..model_index(self.attrs.len()));
            group
        });
        self.by_bytes.insert(bytes, group);
        Ok(group)
    }

    fn tags(&self, group: GroupId) -> &[Tag] {
        let range = &self.tuples[group as usize];
        &self.attrs[range.start as usize..range.end as usize]
    }

    fn value_of(&self, group: GroupId, key: AttrKey) -> Option<ModelValue<'r>> {
        self.tags(group)
            .iter()
            .find(|&&(k, _)| k == key)
            .map(|&(_, index)| self.values[index as usize])
    }
}

/// A number to order by, or `None` for a feature without one.
#[allow(clippy::cast_precision_loss)]
fn order_number(value: Option<ModelValue<'_>>) -> Option<OrderNumber> {
    match value? {
        ModelValue::Int(v) => Some(OrderNumber::Int(v)),
        // Adding zero folds -0.0 into +0.0, so the two zeros tie under
        // `total_cmp`; a NaN has no place in a descending order and sorts
        // with the features that carry no value.
        ModelValue::FloatBits(bits) => {
            let v = f64::from_bits(bits);
            (!v.is_nan()).then_some(OrderNumber::Float(v + 0.0))
        }
        ModelValue::Str(_) | ModelValue::Bool(_) => None,
    }
}

#[derive(Clone, Copy)]
enum OrderNumber {
    Int(i64),
    Float(f64),
}

/// Largest first; features without a number go last. Integers compare
/// exactly; a mixed pair, which no producer emits, compares as floats.
#[allow(clippy::cast_precision_loss)]
fn descending(a: Option<ModelValue<'_>>, b: Option<ModelValue<'_>>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (order_number(a), order_number(b)) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(OrderNumber::Int(a)), Some(OrderNumber::Int(b))) => b.cmp(&a),
        (Some(a), Some(b)) => {
            let float = |n| match n {
                OrderNumber::Int(v) => v as f64,
                OrderNumber::Float(v) => v,
            };
            float(b).total_cmp(&float(a))
        }
    }
}

fn model_index(len: usize) -> u32 {
    u32::try_from(len).expect("tile model index fits u32")
}

enum ModelGeom {
    Sources(Range<u32>),
    Owned(u32),
}

pub(crate) struct ModelFeature {
    pub id: Option<u64>,
    pub kind: GeomKind,
    group: GroupId,
    geom: ModelGeom,
}

pub(crate) struct LayerModel<'r> {
    layer: Layer,
    features: SmallVec<[ModelFeature; 2]>,
    sources: SmallVec<[GeomView<'r>; 2]>,
    owned: Vec<TileGeomBuf>,
    groups: AttrGroups<'r>,
    pub equal_id_cross_group_ties: u64,
}

impl<'r> LayerModel<'r> {
    pub(crate) fn name(&self) -> &'static str {
        self.layer.name()
    }

    pub(crate) fn features(&self) -> &[ModelFeature] {
        &self.features
    }

    pub(crate) fn values(&self) -> &[ModelValue<'r>] {
        &self.groups.values
    }

    pub(crate) fn has_key(&self, key: AttrKey) -> bool {
        self.groups.present[key as usize]
    }

    pub(crate) fn tags(&self, feature: &ModelFeature) -> &[Tag] {
        self.groups.tags(feature.group)
    }

    pub(crate) fn geometry(&self, feature: &ModelFeature) -> impl Iterator<Item = GeomView<'_>> {
        match &feature.geom {
            ModelGeom::Sources(range) => self.sources[range.start as usize..range.end as usize]
                .iter()
                .copied()
                .chain(None),
            ModelGeom::Owned(index) => []
                .iter()
                .copied()
                .chain(Some(self.owned[*index as usize].view())),
        }
    }
}

#[hotpath::measure]
pub(crate) fn compile_layer<'r>(
    layer: Layer,
    records: impl Iterator<Item = (u16, Result<FeatureRecord<'r>, RecordDecodeError>)>,
    zoom: u8,
    line_merge: &mut LineMergeBuffers,
) -> Result<LayerModel<'r>, RecordDecodeError> {
    let mut groups = AttrGroups::default();
    let mut by_shape = FxHashMap::default();
    let mut features = SmallVec::<[ModelFeature; 2]>::new();
    let mut assignments = SmallVec::<[(usize, GeomView<'_>); 4]>::new();
    let mut previous = None;
    let mut equal_id_cross_group_ties = 0;
    for (rank, record) in records {
        let record = record?;
        let kind = record.geom.kind();
        let group = groups.intern(record.attrs)?;
        // A rank change is ordered by the sort key itself, so only ties
        // within one rank count.
        if let Some((id, previous_kind, previous_rank, previous_group)) = previous
            && id == record.id
            && previous_kind == kind
            && previous_rank == rank
            && previous_group != group
        {
            equal_id_cross_group_ties += 1;
        }
        previous = Some((record.id, kind, rank, group));

        // Preserve the existing MVT ocean feature layout: it is also stored
        // in the durable world artifact. Removing this exclusion changes
        // those bytes and requires an OCEAN_POLICY_VERSION bump in ocean/policy.rs
        // and an artifact rebuild. This is a compatibility constraint, not
        // a topology requirement: the merger concatenates complete polygons,
        // and MapLibre's 500-ring cap applies per polygon, not per feature.
        //
        // A layer ranked by hidden tags (water_lines by the OSM `layer` tag,
        // streets and street_polygons by the z-order over it) puts the full
        // rank in the consolidation key: the rank is not a function of the
        // emitted attributes, so it is the only thing that keeps records of
        // different ranks apart. Records arrive in ascending rank, so first
        // appearance orders the features by rank and no feature, nor line
        // merge, spans two. Merging across ranks would paint later-rank
        // geometry at the first rank's position: a footway bridge merged into
        // a ground footway would paint under a ground motorway, and below
        // z11, where link, tunnel and bridge are not emitted, a motorway
        // would paint at its link's rank. Attribute-ranked layers (land)
        // need no stratum: equal attributes mean equal rank.
        let next = features.len();
        let stratum = if layer.ranks_by_hidden_tags() {
            rank
        } else {
            0
        };
        let index = if layer == Layer::Ocean || kind == GeomKind::Point {
            next
        } else {
            *by_shape.entry((kind, stratum, group)).or_insert(next)
        };
        if index == next {
            features.push(ModelFeature {
                id: Some(record.id),
                kind,
                group,
                geom: ModelGeom::Sources(0..1),
            });
        } else {
            let feature = &mut features[index];
            feature.id = None;
            let ModelGeom::Sources(range) = &mut feature.geom else {
                unreachable!()
            };
            range.end += 1;
        }
        assignments.push((index, record.geom));
    }

    // A stable counting sort by feature index keeps interleaved groups
    // contiguous while preserving the record order within each group.
    let mut cursor = 0;
    for feature in &mut features {
        let ModelGeom::Sources(range) = &mut feature.geom else {
            unreachable!()
        };
        let end = cursor + range.end;
        *range = cursor..cursor;
        cursor = end;
    }
    let mut sources = assignments
        .first()
        .map_or_else(SmallVec::new, |&(_, first)| {
            SmallVec::from_elem(first, assignments.len())
        });
    for (index, view) in assignments {
        let ModelGeom::Sources(range) = &mut features[index].geom else {
            unreachable!()
        };
        sources[range.end as usize] = view;
        range.end += 1;
    }

    let owned = compile_lines(&mut features, &sources, zoom, line_merge);

    // The schema's within-layer order for the label layers that declare one.
    // It runs on the finished features: each carries its own attribute group
    // and geometry range or owned index, so moving a feature moves all of it,
    // whereas permuting before the source assignment above would attach
    // geometry to the wrong feature. The sort is stable, so equal values keep
    // the total record order and the output stays deterministic.
    if let Some(key) = layer.descending_by() {
        features.sort_by(|a, b| {
            descending(groups.value_of(a.group, key), groups.value_of(b.group, key))
        });
    }

    Ok(LayerModel {
        layer,
        features,
        sources,
        owned,
        groups,
        equal_id_cross_group_ties,
    })
}

fn compile_lines(
    features: &mut [ModelFeature],
    sources: &[GeomView<'_>],
    zoom: u8,
    line_merge: &mut LineMergeBuffers,
) -> Vec<TileGeomBuf> {
    let mut owned = Vec::new();
    let mut line_parts = SmallVec::<[LinePart<'_>; 8]>::new();
    for feature in features {
        if feature.kind != GeomKind::Line {
            continue;
        }
        let ModelGeom::Sources(range) = &feature.geom else {
            unreachable!()
        };
        let views = &sources[range.start as usize..range.end as usize];
        line_parts.clear();
        line_parts.extend(
            views
                .iter()
                .flat_map(|view| view.parts())
                .map(|(part, points)| LinePart {
                    points,
                    ends: part.ends(),
                }),
        );
        let oversized = line_parts
            .iter()
            .any(|part| part.points.len() > MAX_LINE_VERTICES);
        if !oversized && (zoom == MAX_ZOOM || line_parts.len() == 1) {
            continue;
        }
        let mut out = TileGeomBuf::default();
        if zoom < MAX_ZOOM {
            merge_line_parts(&line_parts, line_merge, &mut out);
        } else {
            for part in &line_parts {
                let len = part.points.len();
                for piece in segment_piece_ranges(len) {
                    let ends = LineEnds {
                        start_on_bound: piece.start == 0 && part.ends.start_on_bound,
                        end_on_bound: piece.end == len && part.ends.end_on_bound,
                    };
                    out.push_line(piece.map(|index| part.points.get(index)), ends);
                }
            }
        }
        feature.geom = ModelGeom::Owned(model_index(owned.len()));
        owned.push(out);
    }

    owned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::{FeatureOrder, RecordOrder};
    use crate::wire_format::encode_feature;

    fn line(id: u64, x: i32, attrs: &[u8]) -> Box<[u8]> {
        let mut geometry = TileGeomBuf::default();
        geometry.push_line([(x, 0), (x + 1, 0)], LineEnds::default());
        encode_feature(id, geometry.view(), attrs)
    }

    fn streets<'r>(records: &[&'r [u8]]) -> LayerModel<'r> {
        compile_layer(
            Layer::Streets,
            records
                .iter()
                .map(|record| (0, FeatureRecord::read(record))),
            MAX_ZOOM,
            &mut LineMergeBuffers::default(),
        )
        .expect("valid streets")
    }

    fn first_x(layer: &LayerModel<'_>, feature: &ModelFeature) -> Vec<i32> {
        layer
            .geometry(feature)
            .map(|view| view.first_point().0)
            .collect()
    }

    const A: &[u8] = &[1, AttrKey::Name as u8, 0, 1, 0, b'a'];
    const B: &[u8] = &[1, AttrKey::Name as u8, 0, 1, 0, b'b'];

    #[test]
    fn interleaved_groups_keep_placement_and_member_order() {
        let a1 = line(1, 10, A);
        let b1 = line(2, 20, B);
        let a2 = line(3, 30, A);
        let b2 = line(4, 40, B);
        let a3 = line(5, 50, A);
        let layer = streets(&[&a1, &b1, &a2, &b2, &a3]);
        let [a, b] = layer.features() else {
            panic!("two groups")
        };
        assert_eq!(first_x(&layer, a), [10, 30, 50]);
        assert_eq!(first_x(&layer, b), [20, 40]);
        assert_eq!((a.id, b.id), (None, None));
    }

    #[test]
    fn feature_order_geometry_before_attrs() {
        let mut records = [line(7, 384, A), line(7, 127, B)];
        records.sort_unstable_by(|a, b| FeatureOrder::cmp(a, b));
        let layer = streets(&[&records[0], &records[1]]);
        let [first, second] = layer.features() else {
            panic!("two groups")
        };
        assert_eq!(first_x(&layer, first), [127]);
        assert_eq!(first_x(&layer, second), [384]);
        assert_eq!(layer.equal_id_cross_group_ties, 1);
    }

    fn labels<'r>(layer: Layer, records: &[&'r [u8]]) -> LayerModel<'r> {
        compile_layer(
            layer,
            records
                .iter()
                .map(|record| (0, FeatureRecord::read(record))),
            MAX_ZOOM,
            &mut LineMergeBuffers::default(),
        )
        .expect("valid labels")
    }

    fn point_with(id: u64, x: i32, key: &str, value: crate::shortbread::AttrValue) -> Box<[u8]> {
        use crate::shortbread::Attr;
        use crate::wire_format::encode_attrs_bytes;
        let mut attrs = Vec::new();
        encode_attrs_bytes(&mut attrs, &[Attr::for_test(key, value, 0)], 14);
        let mut geometry = TileGeomBuf::default();
        geometry.point((x, 0));
        encode_feature(id, geometry.view(), &attrs)
    }

    #[test]
    fn label_layers_order_features_by_descending_value() {
        use crate::shortbread::AttrValue;
        let area = |id, x, v| point_with(id, x, "way_area", AttrValue::Float(v));
        // Record order is ascending by area, with a signed-zero pair and an
        // equal pair that must keep record order.
        let records = [
            area(1, 1, -0.0),
            area(2, 2, 0.0),
            area(3, 3, 5.0),
            area(4, 4, 5.0),
            area(5, 5, 1e9),
        ];
        let refs: Vec<&[u8]> = records.iter().map(|r| &r[..]).collect();
        for layer in [Layer::WaterPolygonsLabels, Layer::BoundaryLabels] {
            let model = labels(layer, &refs);
            let ids: Vec<_> = model.features().iter().map(|f| f.id).collect();
            assert_eq!(ids, [5, 3, 4, 1, 2].map(Some), "{layer:?}");
            let xs: Vec<_> = model
                .features()
                .iter()
                .flat_map(|f| first_x(&model, f))
                .collect();
            assert_eq!(
                xs,
                [5, 3, 4, 1, 2],
                "{layer:?} geometry moved with its feature"
            );
        }
        // A layer without a declared order keeps record order.
        let model = labels(Layer::Pois, &refs);
        let ids: Vec<_> = model.features().iter().map(|f| f.id).collect();
        assert_eq!(ids, [1, 2, 3, 4, 5].map(Some));

        let pop = |id, v| point_with(id, 0, "population", AttrValue::Int(v));
        let records = [pop(1, 10), pop(2, i64::MAX), pop(3, i64::MAX - 1)];
        let refs: Vec<&[u8]> = records.iter().map(|r| &r[..]).collect();
        let model = labels(Layer::PlaceLabels, &refs);
        let ids: Vec<_> = model.features().iter().map(|f| f.id).collect();
        assert_eq!(ids, [2, 3, 1].map(Some), "integers compare exactly");
    }

    #[test]
    fn inline_and_interned_kind_share_a_group() {
        use crate::shortbread::{Attr, AttrValue};
        use crate::wire_format::encode_attrs_bytes;

        let mut interned = Vec::new();
        encode_attrs_bytes(
            &mut interned,
            &[Attr::for_test("kind", AttrValue::Str("town".into()), 0)],
            14,
        );
        let inline = [1, AttrKey::Kind as u8, 0, 4, 0, b't', b'o', b'w', b'n'];
        assert_ne!(interned, inline);
        let first = line(1, 7, &interned);
        let second = line(2, 9, &inline);
        let layer = streets(&[&first, &second]);
        let [feature] = layer.features() else {
            panic!("one decoded group")
        };
        assert_eq!(feature.id, None);
        assert_eq!(first_x(&layer, feature), [7, 9]);
    }
}
