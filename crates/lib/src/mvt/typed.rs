//! Sizes protobuf messages before writing them into the tile buffer.

use protohoggr::{
    WIRE_64BIT, WIRE_LEN, encode_bytes_field_always, encode_tag, encode_varint,
    encode_varint_field_always,
};
use smallvec::SmallVec;

use crate::geometry::tile_geom::{GeomKind, GeomView};
use crate::geometry::tiles::grid::EXTENT;
use crate::shortbread::AttrKey;
use crate::tile_model::{LayerModel, ModelValue};

#[derive(Default)]
pub(crate) struct EncodeScratch {
    sorted_values: SmallVec<[u32; 16]>,
    value_remap: SmallVec<[u32; 16]>,
    features: SmallVec<[FeatureSize; 16]>,
}

#[derive(Clone, Copy)]
struct FeatureSize {
    message: usize,
    tags: usize,
    geometry: usize,
}

#[inline]
fn varint_len(value: u64) -> usize {
    ((u64::BITS - (value | 1).leading_zeros()).div_ceil(7)) as usize
}

fn bytes_field_len(size: usize) -> usize {
    // This encoder only writes fields with one-byte tags.
    1 + varint_len(size as u64) + size
}

fn write_len(buf: &mut Vec<u8>, field: u32, size: usize) {
    encode_tag(buf, field, WIRE_LEN);
    encode_varint(buf, size as u64);
}

fn sort_value(value: ModelValue<'_>) -> (u8, u64, &str) {
    match value {
        ModelValue::Str(text) => (0, 0, text),
        ModelValue::FloatBits(bits) => (2, bits, ""),
        ModelValue::Int(value) => (3, u64::from_ne_bytes(value.to_ne_bytes()), ""),
        ModelValue::Bool(value) => (6, u64::from(value), ""),
    }
}

fn value_len(value: ModelValue<'_>) -> usize {
    match value {
        ModelValue::Str(text) => bytes_field_len(text.len()),
        ModelValue::FloatBits(_) => 9,
        ModelValue::Int(value) => 1 + varint_len(u64::from_ne_bytes(value.to_ne_bytes())),
        ModelValue::Bool(_) => 2,
    }
}

fn write_value(buf: &mut Vec<u8>, value: ModelValue<'_>) {
    write_len(buf, 4, value_len(value));
    match value {
        ModelValue::Str(text) => encode_bytes_field_always(buf, 1, text.as_bytes()),
        ModelValue::FloatBits(bits) => {
            encode_tag(buf, 3, WIRE_64BIT);
            buf.extend_from_slice(&bits.to_le_bytes());
        }
        ModelValue::Int(value) => {
            encode_varint_field_always(buf, 4, u64::from_ne_bytes(value.to_ne_bytes()));
        }
        ModelValue::Bool(value) => encode_varint_field_always(buf, 7, u64::from(value)),
    }
}

#[inline]
fn zigzag(delta: i32) -> u32 {
    u32::from_ne_bytes(((delta << 1) ^ (delta >> 31)).to_ne_bytes())
}

/// The cursor is feature-local and survives both ClosePath and view boundaries.
fn geometry_words<'a>(views: impl Iterator<Item = GeomView<'a>>, mut emit: impl FnMut(u32)) {
    let (mut cx, mut cy) = (0, 0);
    for view in views {
        for (_, points) in view.parts() {
            let mut points = points.iter();
            let (x, y) = points.next().expect("typed part has a first point");
            emit(9);
            emit(zigzag(x - cx));
            emit(zigzag(y - cy));
            (cx, cy) = (x, y);
            if view.kind() == GeomKind::Point {
                continue;
            }

            // The u32 record byte length bounds each part to the MVT
            // command's 29-bit count: every point occupies eight bytes.
            let count = u32::try_from(points.len()).expect("part length fits u32");
            emit(2 | (count << 3));
            for (x, y) in points {
                emit(zigzag(x - cx));
                emit(zigzag(y - cy));
                (cx, cy) = (x, y);
            }
            if view.kind() == GeomKind::Polygon {
                emit(15);
            }
        }
        debug_assert_eq!((cx, cy), view.last_point());
    }
}

#[cfg(test)]
pub(crate) fn view_words(view: GeomView<'_>) -> Vec<u32> {
    let mut words = Vec::new();
    geometry_words(std::iter::once(view), |word| words.push(word));
    words
}

#[cfg(test)]
pub(crate) fn model_words(
    layer: &LayerModel<'_>,
    feature: &crate::tile_model::ModelFeature,
) -> Vec<u32> {
    let mut words = Vec::new();
    geometry_words(layer.geometry(feature), |word| words.push(word));
    words
}

fn encode_layer(buf: &mut Vec<u8>, layer: &LayerModel<'_>, scratch: &mut EncodeScratch) {
    let values = layer.values();
    scratch.sorted_values.clear();
    scratch
        .sorted_values
        .extend((0..values.len()).map(|i| u32::try_from(i).expect("value index fits u32")));
    scratch
        .sorted_values
        .sort_unstable_by_key(|&i| sort_value(values[i as usize]));
    scratch.value_remap.clear();
    scratch.value_remap.resize(values.len(), 0);
    for (new, &old) in scratch.sorted_values.iter().enumerate() {
        scratch.value_remap[old as usize] = u32::try_from(new).expect("value index fits u32");
    }

    let keys = AttrKey::ALPHABETICAL
        .into_iter()
        .filter(|&key| layer.has_key(key));
    let mut key_remap = [0u32; AttrKey::ALL.len()];
    let mut layer_size = bytes_field_len(layer.name().len()) + 5; // extent and version
    for (index, key) in keys.clone().enumerate() {
        key_remap[key as usize] = u32::try_from(index).expect("key index fits u32");
        layer_size += bytes_field_len(key.name().len());
    }
    for &value in values {
        layer_size += bytes_field_len(value_len(value));
    }

    let tags = |feature| {
        layer.tags(feature).iter().flat_map(|&(key, value)| {
            [key_remap[key as usize], scratch.value_remap[value as usize]]
        })
    };
    scratch.features.clear();
    for feature in layer.features() {
        let tags = tags(feature).map(|word| varint_len(u64::from(word))).sum();
        let mut geometry = 0;
        geometry_words(layer.geometry(feature), |word| {
            geometry += varint_len(u64::from(word));
        });
        let id_size = feature.id.map_or(0, |id| 1 + varint_len(id));
        let tags_size = if tags == 0 { 0 } else { bytes_field_len(tags) };
        let message = id_size + tags_size + 2 + bytes_field_len(geometry);
        layer_size += bytes_field_len(message);
        scratch.features.push(FeatureSize {
            message,
            tags,
            geometry,
        });
    }

    buf.reserve(bytes_field_len(layer_size));
    write_len(buf, 3, layer_size);
    let layer_start = buf.len();
    encode_bytes_field_always(buf, 1, layer.name().as_bytes());
    for (feature, size) in layer.features().iter().zip(&scratch.features) {
        write_len(buf, 2, size.message);
        if let Some(id) = feature.id {
            encode_varint_field_always(buf, 1, id);
        }
        if size.tags != 0 {
            write_len(buf, 2, size.tags);
            for tag in tags(feature) {
                encode_varint(buf, u64::from(tag));
            }
        }
        encode_varint_field_always(buf, 3, feature.kind as u64);
        write_len(buf, 4, size.geometry);
        geometry_words(layer.geometry(feature), |word| {
            encode_varint(buf, u64::from(word));
        });
    }
    for key in keys {
        encode_bytes_field_always(buf, 3, key.name().as_bytes());
    }
    for &index in &scratch.sorted_values {
        write_value(buf, values[index as usize]);
    }
    encode_varint_field_always(buf, 5, u64::from(EXTENT.unsigned_abs()));
    encode_varint_field_always(buf, 15, 2);
    debug_assert_eq!(buf.len() - layer_start, layer_size);
}

#[hotpath::measure]
pub(crate) fn encode_tile_into(
    buf: &mut Vec<u8>,
    layers: &[&LayerModel<'_>],
    scratch: &mut EncodeScratch,
) {
    buf.clear();
    for layer in layers {
        encode_layer(buf, layer, scratch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::line_merge::LineMergeBuffers;
    use crate::geometry::tile_geom::{LineEnds, TileGeomBuf};
    use crate::shortbread::Layer;
    use crate::tile_model::compile_layer;
    use crate::wire_format::{FeatureRecord, encode_feature};

    #[test]
    fn alphabetical_keys_match_name_order() {
        let mut expected = AttrKey::ALL;
        expected.sort_by_key(|key| key.name());
        assert_eq!(AttrKey::ALPHABETICAL, expected);
    }

    /// The production encoder against the legacy owned-model encoder on the
    /// same records: key order, value order by type then content, tag
    /// remapping, explicit ids and geometry must give identical bytes. The
    /// value-table tests in `mvt/tests.rs` exercise only the legacy fixture
    /// encoder, so this is what pins the production table rules.
    #[test]
    fn production_encoder_matches_legacy_encoder_bytes() {
        use crate::shortbread::{Attr, AttrValue};
        use crate::wire_format::{add_feature_to_layer, encode_attrs_bytes};

        let attr_sets: [&[(&str, AttrValue)]; 5] = [
            &[
                ("name", AttrValue::Str("town".into())),
                ("admin_level", AttrValue::Int(-3)),
                ("way_area", AttrValue::Float(-0.0)),
            ],
            &[
                ("kind", AttrValue::Str("town".into())),
                ("bridge", AttrValue::Bool(true)),
                ("admin_level", AttrValue::Int(42)),
            ],
            &[
                ("way_area", AttrValue::Float(0.0)),
                ("name", AttrValue::Str("alpha".into())),
                ("bridge", AttrValue::Bool(false)),
            ],
            &[(
                "way_area",
                AttrValue::Float(f64::from_bits(0x7ff8_0000_0000_0001)),
            )],
            &[],
        ];
        let mut records = Vec::new();
        for (index, attrs) in attr_sets.iter().enumerate() {
            let attrs: Vec<_> = attrs
                .iter()
                .map(|(key, value)| Attr::for_test(key, value.clone(), 0))
                .collect();
            let mut bytes = Vec::new();
            encode_attrs_bytes(&mut bytes, &attrs, 14);
            let mut geometry = TileGeomBuf::default();
            let at = i32::try_from(index).expect("small index") * 300;
            geometry.point((at, 4096 - at));
            records.push(encode_feature(
                u64::try_from(index).expect("small index"),
                geometry.view(),
                &bytes,
            ));
        }

        let layer = compile_layer(
            Layer::Pois,
            records
                .iter()
                .map(|record| (0, FeatureRecord::read(record))),
            14,
            &mut LineMergeBuffers::default(),
        )
        .expect("compile point layer");
        let mut actual = Vec::new();
        encode_tile_into(&mut actual, &[&layer], &mut EncodeScratch::default());

        let mut legacy = crate::mvt::FixtureLayer::new(Layer::Pois.name());
        for record in &records {
            add_feature_to_layer(&mut legacy, record).expect("legacy decode");
        }
        assert_eq!(actual, crate::mvt::encode_tile(&[&legacy]));
    }

    #[test]
    fn merged_view_cursor_sizing() {
        let record = |points| {
            let mut geometry = TileGeomBuf::default();
            geometry.push_line(points, LineEnds::default());
            encode_feature(7, geometry.view(), &[0])
        };
        let first = record([(0, 0), (4096, 0)]);
        let second = record([(0, 0), (5, 0)]);
        let layer = compile_layer(
            Layer::Streets,
            [&first, &second]
                .into_iter()
                .map(|record| (0, FeatureRecord::read(record))),
            14,
            &mut LineMergeBuffers::default(),
        )
        .expect("compile two coalesced lines");
        let mut encoded = Vec::new();
        let mut scratch = EncodeScratch::default();
        encode_tile_into(&mut encoded, &[&layer], &mut scratch);
        let parsed = crate::mvt::fixture::parse_fixture_tile(&encoded).expect("sized tile decodes");
        let feature = &parsed.layers[0].features[0];
        assert_eq!(feature.feature_id, None);
        assert_eq!(
            feature.feature_geometry,
            [9, 0, 0, 10, 8192, 0, 9, 8191, 0, 10, 10, 0]
        );
        let mut packed = Vec::new();
        for &word in &feature.feature_geometry {
            encode_varint(&mut packed, u64::from(word));
        }
        assert_eq!(scratch.features[0].geometry, packed.len());
    }
}
