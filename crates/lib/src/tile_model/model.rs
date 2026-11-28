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
    records: impl Iterator<Item = Result<FeatureRecord<'r>, RecordDecodeError>>,
    zoom: u8,
    line_merge: &mut LineMergeBuffers,
) -> Result<LayerModel<'r>, RecordDecodeError> {
    let mut groups = AttrGroups::default();
    let mut by_shape = FxHashMap::default();
    let mut features = SmallVec::<[ModelFeature; 2]>::new();
    let mut assignments = SmallVec::<[(usize, GeomView<'_>); 4]>::new();
    let mut previous = None;
    let mut equal_id_cross_group_ties = 0;
    for record in records {
        let record = record?;
        let kind = record.geom.kind();
        let group = groups.intern(record.attrs)?;
        if let Some((id, previous_kind, previous_group)) = previous
            && id == record.id
            && previous_kind == kind
            && previous_group != group
        {
            equal_id_cross_group_ties += 1;
        }
        previous = Some((record.id, kind, group));

        // Preserve the existing MVT ocean feature layout: it is also stored
        // in the durable world artifact. Removing this exclusion changes
        // those bytes and requires an OCEAN_POLICY_VERSION bump in ocean/policy.rs
        // and an artifact rebuild. This is a compatibility constraint, not
        // a topology requirement: the merger concatenates complete polygons,
        // and MapLibre's 500-ring cap applies per polygon, not per feature.
        let next = features.len();
        let index = if layer == Layer::Ocean || kind == GeomKind::Point {
            next
        } else {
            *by_shape.entry((kind, group)).or_insert(next)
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
            records.iter().map(|record| FeatureRecord::read(record)),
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
