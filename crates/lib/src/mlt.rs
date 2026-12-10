//! MapLibre Tile encoding from the shared borrowed tile model.
//!
//! Features go straight into mlt-core's columnar `LayerWriter`: strings stay
//! borrowed from the batch records, coordinates are copied once into the
//! writer's flat storage, and one writer's buffers serve every layer of the
//! tile. mlt-core documents the writer as encoding exactly as the same
//! features in a `TileLayer` would; the tests hold that against the owned
//! `geo_types` path this module used before, byte for byte.

use crate::geometry::tile_geom::{GeomKind, GeomView, PointsView};
use crate::shortbread::{AttrKey, ValueType};
use crate::tile_model::{LayerModel, ModelValue};
use mlt_core::encoder::{EncoderConfig, Profile};
use mlt_core::geo_types::Coord;
#[cfg(test)]
use mlt_core::geo_types::{Geometry, MultiLineString, MultiPolygon, Point, Polygon};
use mlt_core::{GeometryType, LayerWriter, PropKind, PropValueRef};

pub(crate) fn encode_tile(layers: &[&LayerModel<'_>]) -> Result<Vec<u8>, mlt_core::MltError> {
    let extent = crate::geometry::tiles::grid::EXTENT.unsigned_abs();
    let mut out = Vec::new();
    let Some(first) = layers.first() else {
        return Ok(out);
    };
    let mut writer = LayerWriter::new(first.name(), extent)?;
    for layer in layers {
        writer.reset(layer.name(), extent)?;
        let mut keys = [None; AttrKey::ALL.len()];
        for key in AttrKey::ALPHABETICAL
            .into_iter()
            .filter(|&key| layer.has_key(key))
        {
            let kind = match key.value_type() {
                ValueType::Str => PropKind::Str,
                ValueType::Float => PropKind::F64,
                ValueType::Int => PropKind::I64,
                ValueType::Bool => PropKind::Bool,
            };
            keys[key as usize] = Some(writer.add_property(key.name(), kind)?);
        }

        let values = layer.values();
        for feature in layer.features() {
            let views = || layer.geometry(feature);
            let mut feature_writer = writer.feature(geometry_type(feature.kind, views()));
            feature_writer.id(feature.id);
            write_geometry(&mut feature_writer, feature.kind, views())?;
            // The first value wins when a record repeats a key; the writer
            // itself keeps the last, so the repeats never reach it.
            let mut seen = [false; AttrKey::ALL.len()];
            for &(key, index) in layer.tags(feature) {
                let key = key as usize;
                if std::mem::replace(&mut seen[key], true) {
                    continue;
                }
                let value = match values[index as usize] {
                    ModelValue::Str(value) => PropValueRef::Str(value),
                    ModelValue::FloatBits(bits) => PropValueRef::F64(f64::from_bits(bits)),
                    ModelValue::Int(value) => PropValueRef::I64(value),
                    ModelValue::Bool(value) => PropValueRef::Bool(value),
                };
                feature_writer.property(keys[key].expect("present key has a column"), value)?;
            }
            feature_writer.finish()?;
        }
        // Feature order is part of the output: the label layers carry the
        // schema's descending order from `compile_layer`, so an encoder
        // profile that reorders features (a spatial or id sort trial) would
        // break it and must not be enabled for those layers.
        out.extend_from_slice(&writer.encode(EncoderConfig::from_profile(Profile::default()))?);
    }
    Ok(out)
}

/// The single type for one part or polygon, the multi type for more, as
/// the owned geometry used to choose.
fn geometry_type<'r>(kind: GeomKind, views: impl Iterator<Item = GeomView<'r>>) -> GeometryType {
    let more_than_one = |count: usize| count > 1;
    match kind {
        GeomKind::Point => GeometryType::Point,
        GeomKind::Line => {
            if more_than_one(views.map(|view| view.parts().count()).sum()) {
                GeometryType::MultiLineString
            } else {
                GeometryType::LineString
            }
        }
        GeomKind::Polygon => {
            if more_than_one(views.map(|view| view.components().count()).sum()) {
                GeometryType::MultiPolygon
            } else {
                GeometryType::Polygon
            }
        }
    }
}

fn coords(points: PointsView<'_>) -> impl Iterator<Item = Coord<i32>> + '_ {
    points.iter().map(|(x, y)| Coord { x, y })
}

fn write_geometry<'r>(
    writer: &mut mlt_core::FeatureWriter<'_, '_>,
    kind: GeomKind,
    mut views: impl Iterator<Item = GeomView<'r>>,
) -> Result<(), mlt_core::MltError> {
    match kind {
        GeomKind::Point => {
            let (x, y) = views
                .next()
                .expect("point feature has geometry")
                .first_point();
            writer.points([Coord { x, y }])?;
        }
        GeomKind::Line => {
            for (_, points) in views.flat_map(GeomView::parts) {
                writer.line(coords(points))?;
            }
        }
        GeomKind::Polygon => {
            // Typed rings are stored open. The encoder stores a ring
            // without its closing vertex either way, and the old path's
            // closed `geo_types` rings encode to the same bytes (the tests
            // compare them).
            for component in views.flat_map(GeomView::components) {
                writer.exterior_ring(coords(component.outer))?;
                for hole in component.holes() {
                    writer.hole(coords(hole))?;
                }
            }
        }
    }
    Ok(())
}

/// The owned geometry the encoder was fed before it moved to `LayerWriter`,
/// kept as the tests' byte and geometry oracle.
#[cfg(test)]
fn line_string(points: PointsView<'_>) -> mlt_core::geo_types::LineString<i32> {
    mlt_core::geo_types::LineString(coords(points).collect())
}

#[cfg(test)]
fn feature_geometry<'r>(
    kind: GeomKind,
    mut views: impl Iterator<Item = GeomView<'r>>,
) -> Geometry<i32> {
    match kind {
        GeomKind::Point => {
            let (x, y) = views
                .next()
                .expect("point feature has geometry")
                .first_point();
            Geometry::Point(Point::new(x, y))
        }
        GeomKind::Line => {
            let mut lines = views
                .flat_map(GeomView::parts)
                .map(|(_, points)| line_string(points));
            let first = lines.next().expect("line feature has geometry");
            match lines.next() {
                None => Geometry::LineString(first),
                Some(second) => Geometry::MultiLineString(MultiLineString(
                    [first, second].into_iter().chain(lines).collect(),
                )),
            }
        }
        GeomKind::Polygon => {
            let mut polygons = views.flat_map(GeomView::components).map(|component| {
                Polygon::new(
                    line_string(component.outer),
                    component.holes().map(line_string).collect(),
                )
            });
            let first = polygons.next().expect("polygon feature has geometry");
            match polygons.next() {
                None => Geometry::Polygon(first),
                Some(second) => Geometry::MultiPolygon(MultiPolygon(
                    [first, second].into_iter().chain(polygons).collect(),
                )),
            }
        }
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MltColumnModel {
    pub key: &'static str,
    pub column_type: ValueType,
}

#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MltGeometryMix {
    pub points: usize,
    pub lines: usize,
    pub polygons: usize,
}

#[cfg(test)]
pub(crate) struct MltLayerModel {
    pub name: &'static str,
    pub feature_count: usize,
    pub geometry_mix: MltGeometryMix,
    pub columns: Vec<MltColumnModel>,
}

#[cfg(test)]
pub(crate) struct MltTileModel {
    pub layers: Vec<MltLayerModel>,
}

#[cfg(test)]
pub(crate) fn build_tile_model(layers: &[&LayerModel<'_>]) -> MltTileModel {
    let layers = layers
        .iter()
        .map(|layer| {
            let mut geometry_mix = MltGeometryMix::default();
            for feature in layer.features() {
                match feature.kind {
                    GeomKind::Point => geometry_mix.points += 1,
                    GeomKind::Line => geometry_mix.lines += 1,
                    GeomKind::Polygon => geometry_mix.polygons += 1,
                }
            }
            MltLayerModel {
                name: layer.name(),
                feature_count: layer.features().len(),
                geometry_mix,
                columns: AttrKey::ALPHABETICAL
                    .into_iter()
                    .filter(|&key| layer.has_key(key))
                    .map(|key| MltColumnModel {
                        key: key.name(),
                        column_type: key.value_type(),
                    })
                    .collect(),
            }
        })
        .collect();
    MltTileModel { layers }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::line_merge::LineMergeBuffers;
    use crate::shortbread::{AttrValue, Layer};
    use crate::tile_model::{FixtureFeature, FixtureLayer, GeomType, Value};
    use crate::wire_format::{FeatureRecord, encode_feature_data};

    fn fixture_records(layer: &FixtureLayer) -> Vec<Box<[u8]>> {
        layer
            .features()
            .iter()
            .map(|feature| {
                let attrs: Vec<_> = feature
                    .tags
                    .iter()
                    .map(|&(k, v)| {
                        let value = match layer.test_value(v) {
                            Value::String(value) => AttrValue::Str(value.clone().into()),
                            Value::Int(value) => AttrValue::Int(*value),
                            Value::Bool(value) => AttrValue::Bool(*value),
                            Value::Double(value) => AttrValue::Float(*value),
                        };
                        (layer.test_key(k), value, 0)
                    })
                    .collect();
                encode_feature_data(
                    feature.id.unwrap_or_default(),
                    feature.geom_type,
                    &feature.geometry,
                    &attrs,
                    14,
                )
            })
            .collect()
    }

    fn compile_fixture(records: &[Box<[u8]>]) -> LayerModel<'_> {
        compile_fixture_as(Layer::Ocean, records)
    }

    fn compile_fixture_as(layer: Layer, records: &[Box<[u8]>]) -> LayerModel<'_> {
        crate::tile_model::compile_layer(
            layer,
            records.iter().map(|data| (0, FeatureRecord::read(data))),
            14,
            &mut LineMergeBuffers::default(),
        )
        .expect("fixture compiles")
    }

    fn fixture_model(layer: &FixtureLayer) -> MltTileModel {
        let records = fixture_records(layer);
        super::build_tile_model(&[&compile_fixture(&records)])
    }

    fn encode_fixture(layer: &FixtureLayer) -> Result<Vec<u8>, mlt_core::MltError> {
        let records = fixture_records(layer);
        encode_checked(&[&compile_fixture(&records)])
    }

    /// The encoder as it was before `LayerWriter`: owned `geo_types`
    /// geometry and `PropValue`s through a `TileLayer`.
    fn encode_via_tile_layer(layers: &[&LayerModel<'_>]) -> Result<Vec<u8>, mlt_core::MltError> {
        use mlt_core::PropValue;
        let mut out = Vec::new();
        for layer in layers {
            let mut builder = mlt_core::TileLayer::builder(
                layer.name(),
                crate::geometry::tiles::grid::EXTENT.unsigned_abs(),
            )?;
            let mut keys = [None; AttrKey::ALL.len()];
            for key in AttrKey::ALPHABETICAL
                .into_iter()
                .filter(|&key| layer.has_key(key))
            {
                let kind = match key.value_type() {
                    ValueType::Str => PropKind::Str,
                    ValueType::Float => PropKind::F64,
                    ValueType::Int => PropKind::I64,
                    ValueType::Bool => PropKind::Bool,
                };
                keys[key as usize] = Some(builder.add_property(key.name(), kind)?);
            }
            for feature in layer.features() {
                let geometry = feature_geometry(feature.kind, layer.geometry(feature));
                let mut feature_builder = builder.feature(geometry);
                feature_builder.id(feature.id);
                let mut seen = [false; AttrKey::ALL.len()];
                for &(key, index) in layer.tags(feature) {
                    let key = key as usize;
                    if std::mem::replace(&mut seen[key], true) {
                        continue;
                    }
                    let value = match layer.values()[index as usize] {
                        ModelValue::Str(value) => PropValue::Str(Some(value.into())),
                        ModelValue::FloatBits(bits) => PropValue::F64(Some(f64::from_bits(bits))),
                        ModelValue::Int(value) => PropValue::I64(Some(value)),
                        ModelValue::Bool(value) => PropValue::Bool(Some(value)),
                    };
                    feature_builder.property(keys[key].expect("column"), value)?;
                }
                feature_builder.finish()?;
            }
            out.extend_from_slice(
                &builder
                    .finish()
                    .encode(EncoderConfig::from_profile(Profile::default()))?,
            );
        }
        Ok(out)
    }

    /// `encode_tile`, asserted byte-identical to the `TileLayer` path.
    fn encode_checked(layers: &[&LayerModel<'_>]) -> Result<Vec<u8>, mlt_core::MltError> {
        let bytes = super::encode_tile(layers)?;
        assert_eq!(
            bytes,
            encode_via_tile_layer(layers)?,
            "LayerWriter output differs from TileLayer output"
        );
        Ok(bytes)
    }

    #[test]
    fn writer_reused_across_layers_matches_tile_layer() {
        // Streets consolidates equal-attribute lines into one feature with
        // several source views; the differing one stays a singleton.
        let mut lines = FixtureLayer::new("streets");
        let kind = lines.intern_key("kind");
        let residential = lines.intern_value(Value::String("residential".to_string()));
        let primary = lines.intern_value(Value::String("primary".to_string()));
        for (id, geometry, value) in [
            (1, vec![9, 0, 0, 10, 2, 0], residential),
            (2, vec![9, 40, 40, 10, 6, 6], residential),
            (3, vec![9, 80, 0, 10, 0, 8], primary),
        ] {
            lines.add_feature(FixtureFeature {
                id: Some(id),
                geom_type: GeomType::LineString,
                geometry,
                tags: vec![(kind, value)],
            });
        }
        let mut polygons = FixtureLayer::new("polygons");
        let flag = polygons.intern_key("bridge");
        let yes = polygons.intern_value(Value::Bool(true));
        polygons.add_feature(FixtureFeature {
            id: Some(2),
            geom_type: GeomType::Polygon,
            geometry: vec![9, 0, 0, 26, 20, 0, 0, 20, 19, 0, 15],
            tags: vec![(flag, yes)],
        });
        let line_records = fixture_records(&lines);
        let polygon_records = fixture_records(&polygons);
        let line_model = compile_fixture_as(Layer::Streets, &line_records);
        let polygon_model = compile_fixture(&polygon_records);
        assert!(
            line_model.features().len() < 3,
            "the streets fixture consolidates"
        );
        let bytes = encode_checked(&[&line_model, &polygon_model, &line_model]).expect("encode");
        let names: Vec<_> = parse_decoded_layers(&bytes)
            .expect("parse")
            .iter()
            .map(|layer| {
                let mlt_core::Layer::Tag01(layer) = layer else {
                    panic!("expected tag01 layer");
                };
                layer.name().to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                Layer::Streets.name(),
                Layer::Ocean.name(),
                Layer::Streets.name()
            ]
        );
        assert!(super::encode_tile(&[]).expect("empty").is_empty());
    }

    use mlt_core::LendingIterator as _;
    use serde::Deserialize;
    use serde_json::{Number, Value as JsonValue};
    use std::collections::BTreeMap;

    #[test]
    fn producer_multipolygon_round_trip_keeps_roles_with_each_outer() {
        use crate::geometry::poly::polygon::RingRole;
        use crate::geometry::tile_geom::TileGeomBuf;
        use crate::wire_format::encode_feature;

        let square =
            |x: i32, y: i32, d: i32| [(x, y), (x + d, y), (x + d, y + d), (x, y + d), (x, y)];
        let mut geometry = TileGeomBuf::default();
        for x in [10, 50] {
            assert!(geometry.push_ring(RingRole::Outer, &square(x, 10, 20)));
            assert!(geometry.push_ring(RingRole::Hole, &square(x + 4, 14, 5)));
        }
        let records = [encode_feature(7, geometry.view(), &[0])];
        let model = compile_fixture(&records);
        let bytes = encode_checked(&[&model]).expect("encode typed multipolygon");
        let decoded = to_features(&bytes).expect("to features");
        let Geometry::MultiPolygon(polygons) = &decoded.features[0].geometry else {
            panic!("expected multipolygon");
        };
        assert_eq!(polygons.0.len(), 2);
        for (polygon, x) in polygons.0.iter().zip([10, 50]) {
            assert_eq!(polygon.exterior().0[0], Coord { x, y: 10 });
            assert_eq!(polygon.interiors().len(), 1);
            assert_eq!(polygon.interiors()[0].0[0], Coord { x: x + 4, y: 14 });
        }
    }

    fn parse_decoded_layers<'a>(
        encoded: &'a [u8],
    ) -> mlt_core::MltResult<Vec<mlt_core::ParsedLayer<'a>>> {
        Ok(decode_layers(encoded)?.0)
    }

    /// Decoded layers plus the decoder that decoded them. Since mlt-core 0.24
    /// `FeatureCollection::from_layers` takes that decoder, so the string copies
    /// it makes count against the same memory budget as the decode.
    fn decode_layers(
        encoded: &[u8],
    ) -> mlt_core::MltResult<(Vec<mlt_core::ParsedLayer<'_>>, mlt_core::Decoder)> {
        let mut parser = mlt_core::Parser::default();
        let layers = parser.parse_layers(encoded)?;
        let mut decoder = mlt_core::Decoder::default();
        let decoded = decoder.decode_all(layers)?;
        Ok((decoded, decoder))
    }

    fn to_features(encoded: &[u8]) -> mlt_core::MltResult<mlt_core::geojson::FeatureCollection> {
        let (layers, mut decoder) = decode_layers(encoded)?;
        mlt_core::geojson::FeatureCollection::from_layers(layers, &mut decoder)
    }

    fn point_geom() -> Vec<u32> {
        vec![9, 50, 50]
    }

    #[test]
    fn property_lookup_preserves_indices_above_u16() {
        let mut layer = FixtureLayer::new("wide");
        // Filler keys no feature carries, so the profile key lands at 65536.
        for i in 0..65_536_u32 {
            layer.intern_key(&format!("key_{i}"));
            layer.intern_value(Value::Int(i64::from(i)));
        }
        let key = layer.intern_key("population");
        let value = layer.intern_value(Value::Int(65_536));
        assert_eq!((key, value), (65_536, 65_536));
        let feature = FixtureFeature {
            id: None,
            geom_type: GeomType::Point,
            geometry: point_geom(),
            tags: vec![(key, value)],
        };
        layer.add_feature(feature);
        let model = fixture_model(&layer);
        assert_eq!(model.layers[0].columns.len(), 1);
        assert_eq!(model.layers[0].columns[0].key, "population");
    }

    #[test]
    fn encode_tile_uses_upstream_mlt_core() {
        let mut layer = FixtureLayer::new("test");
        let key = layer.intern_key("kind");
        let val = layer.intern_value(Value::String("town".to_string()));
        layer.add_feature(FixtureFeature {
            id: Some(7),
            geom_type: GeomType::Point,
            geometry: point_geom(),
            tags: vec![(key, val)],
        });

        let encoded = encode_fixture(&layer).expect("mlt encode should succeed");
        assert!(!encoded.is_empty());

        let parsed = parse_decoded_layers(&encoded).expect("encoded mlt should parse");
        assert_eq!(parsed.len(), 1);
        let mlt_core::Layer::Tag01(l01) = &parsed[0] else {
            panic!("expected tag01 layer");
        };
        assert_eq!(l01.name(), Layer::Ocean.name());
        assert_eq!(l01.extent().get(), 4096);
    }

    #[test]
    fn build_tile_model_tracks_geometry_mix_and_sparse_columns() {
        let mut layer = FixtureLayer::new("mixed");
        let key_name = layer.intern_key("name");
        let key_level = layer.intern_key("population");
        let v_name = layer.intern_value(Value::String("main".to_string()));
        let v_level = layer.intern_value(Value::Int(5));

        layer.add_feature(FixtureFeature {
            id: Some(1),
            geom_type: GeomType::Point,
            geometry: point_geom(),
            tags: vec![(key_name, v_name)],
        });
        layer.add_feature(FixtureFeature {
            id: Some(2),
            geom_type: GeomType::LineString,
            geometry: vec![9, 0, 0, 10, 2, 0],
            tags: vec![(key_level, v_level)],
        });
        layer.add_feature(FixtureFeature {
            id: Some(3),
            geom_type: GeomType::Polygon,
            geometry: vec![9, 0, 0, 26, 20, 0, 0, 20, 19, 0, 15],
            tags: vec![],
        });

        let model = fixture_model(&layer);
        let lm = &model.layers[0];
        assert_eq!(lm.geometry_mix.points, 1);
        assert_eq!(lm.geometry_mix.lines, 1);
        assert_eq!(lm.geometry_mix.polygons, 1);
        assert_eq!(lm.columns[0].key, "name");
        assert_eq!(lm.columns[1].key, "population");
    }

    #[test]
    fn build_tile_model_maps_pipeline_value_types() {
        let mut layer = FixtureLayer::new("types");
        let ks = layer.intern_key("name");
        let kd = layer.intern_key("way_area");
        let ki = layer.intern_key("population");
        let kb = layer.intern_key("bridge");

        let vs = layer.intern_value(Value::String("a".to_string()));
        let vd = layer.intern_value(Value::Double(2.5));
        let vi = layer.intern_value(Value::Int(-3));
        let vb = layer.intern_value(Value::Bool(true));

        layer.add_feature(FixtureFeature {
            id: Some(1),
            geom_type: GeomType::Point,
            geometry: point_geom(),
            tags: vec![(ks, vs), (kd, vd), (ki, vi), (kb, vb)],
        });

        let model = fixture_model(&layer);
        let cols = &model.layers[0].columns;
        assert_eq!(
            cols.iter().find(|c| c.key == "name").map(|c| c.column_type),
            Some(ValueType::Str)
        );
        assert_eq!(
            cols.iter()
                .find(|c| c.key == "way_area")
                .map(|c| c.column_type),
            Some(ValueType::Float)
        );
        assert_eq!(
            cols.iter()
                .find(|c| c.key == "population")
                .map(|c| c.column_type),
            Some(ValueType::Int)
        );
        assert_eq!(
            cols.iter()
                .find(|c| c.key == "bridge")
                .map(|c| c.column_type),
            Some(ValueType::Bool)
        );
    }

    #[derive(Debug, Deserialize)]
    struct GeometryFixture {
        id: String,
        description: String,
        geom_type: String,
        geometry: Vec<u32>,
        expected_geojson_type: String,
    }

    #[derive(Debug, Deserialize)]
    struct PropertyFixtureCase {
        id: String,
        features: Vec<PropertyFeatureFixture>,
        expected: Vec<PropertyExpectation>,
    }

    #[derive(Debug, Deserialize)]
    struct PropertyFeatureFixture {
        id: u64,
        geom_type: String,
        geometry: Vec<u32>,
        tags: Vec<PropertyTagFixture>,
    }

    #[derive(Debug, Deserialize)]
    struct PropertyTagFixture {
        key: String,
        #[serde(rename = "type")]
        value_type: String,
        value: String,
    }

    #[derive(Debug, Deserialize)]
    struct PropertyExpectation {
        key: String,
        kind: String,
        non_null: usize,
    }

    fn fixture_geom_type(raw: &str) -> GeomType {
        match raw {
            "point" => GeomType::Point,
            "line" => GeomType::LineString,
            "polygon" => GeomType::Polygon,
            _ => panic!("unknown fixture geom_type"),
        }
    }

    fn geometry_name(geom: &Geometry<i32>) -> &'static str {
        match geom {
            Geometry::Point(_) => "Point",
            Geometry::LineString(_) => "LineString",
            Geometry::Polygon(_) => "Polygon",
            Geometry::MultiPoint(_) => "MultiPoint",
            Geometry::MultiLineString(_) => "MultiLineString",
            Geometry::MultiPolygon(_) => "MultiPolygon",
            Geometry::Line(_) => "Line",
            Geometry::Rect(_) => "Rect",
            Geometry::Triangle(_) => "Triangle",
            Geometry::GeometryCollection(_) => "GeometryCollection",
        }
    }

    fn mvt_value_to_json(value: &Value) -> JsonValue {
        match value {
            Value::String(v) => JsonValue::String(v.clone()),
            Value::Double(v) => Number::from_f64(*v).map_or(JsonValue::Null, JsonValue::Number),
            Value::Int(v) => JsonValue::Number((*v).into()),
            Value::Bool(v) => JsonValue::Bool(*v),
        }
    }

    fn expected_feature_properties(
        layer: &FixtureLayer,
        feature: &FixtureFeature,
    ) -> BTreeMap<String, JsonValue> {
        let mut props = BTreeMap::new();
        for &(k_idx, v_idx) in &feature.tags {
            let key = layer.test_key(k_idx);
            let value = layer.test_value(v_idx);
            props.insert(key.to_string(), mvt_value_to_json(value));
        }
        props.insert(
            "_layer".to_string(),
            JsonValue::String(Layer::Ocean.name().to_string()),
        );
        props.insert("_extent".to_string(), JsonValue::Number(4096.into()));
        props
    }

    #[test]
    fn mlt_semantic_roundtrip_preserves_geometry_and_properties() {
        let mut layer = FixtureLayer::new("semantic");
        let k_kind = layer.intern_key("kind");
        let k_name = layer.intern_key("name");
        let k_pop = layer.intern_key("population");
        let k_ratio = layer.intern_key("way_area");
        let k_rank = layer.intern_key("admin_level");
        let k_visible = layer.intern_key("bridge");

        let v_kind_city = layer.intern_value(Value::String("city".to_string()));
        let v_kind_road = layer.intern_value(Value::String("residential".to_string()));
        let v_kind_land = layer.intern_value(Value::String("forest".to_string()));
        let v_name_oslo = layer.intern_value(Value::String("Oslo".to_string()));
        let v_pop = layer.intern_value(Value::Int(700_000));
        let v_ratio = layer.intern_value(Value::Double(1.25));
        let v_rank = layer.intern_value(Value::Int(-2));
        let v_visible = layer.intern_value(Value::Bool(true));

        layer.add_feature(FixtureFeature {
            id: Some(101),
            geom_type: GeomType::Point,
            geometry: vec![9, 50, 34],
            tags: vec![(k_kind, v_kind_city), (k_name, v_name_oslo), (k_pop, v_pop)],
        });
        layer.add_feature(FixtureFeature {
            id: Some(102),
            geom_type: GeomType::LineString,
            geometry: vec![9, 4, 4, 18, 0, 16, 16, 0],
            tags: vec![(k_kind, v_kind_road), (k_ratio, v_ratio), (k_rank, v_rank)],
        });
        layer.add_feature(FixtureFeature {
            id: Some(103),
            geom_type: GeomType::Polygon,
            geometry: vec![9, 0, 0, 26, 20, 0, 0, 20, 19, 0, 15],
            tags: vec![(k_kind, v_kind_land), (k_visible, v_visible)],
        });

        let expected_by_id: BTreeMap<u64, (Geometry<i32>, BTreeMap<String, JsonValue>)> = layer
            .features()
            .iter()
            .map(|feature| {
                let id = feature.id.expect("semantic fixture features must have ids");
                let view =
                    crate::test_support::typed_geometry(feature.geom_type, &feature.geometry);
                let kind = view.view().kind();
                let geom = feature_geometry(kind, std::iter::once(view.view()));
                let props = expected_feature_properties(&layer, feature);
                (id, (geom, props))
            })
            .collect();

        let encoded = encode_fixture(&layer).expect("mlt encode should succeed");
        assert_eq!(
            parse_decoded_layers(&encoded)
                .expect("mlt parse should succeed")
                .len(),
            1
        );
        let fc = to_features(&encoded).expect("feature collection conversion");
        assert_eq!(fc.features.len(), expected_by_id.len());

        for got in &fc.features {
            let id = got.id.expect("decoded feature should have id");
            let (want_geom, want_props) = expected_by_id
                .get(&id)
                .expect("decoded feature id should exist in source");
            assert_eq!(&got.geometry, want_geom, "geometry mismatch for id {id}");
            assert_eq!(
                &got.properties, want_props,
                "properties mismatch for id {id}"
            );
        }
    }

    #[test]
    fn mlt_geometry_fixtures_roundtrip() {
        let fixtures_json = include_str!("../tests/fixtures/mlt_fixtures/geometry_fixtures.json");
        let fixtures: Vec<GeometryFixture> =
            serde_json::from_str(fixtures_json).expect("valid fixture");

        for fixture in fixtures {
            if fixture.expected_geojson_type == "MultiPoint" {
                continue; // Multipoints are archive-reader input only.
            }
            let mut layer = FixtureLayer::new("fixture");
            let key = layer.intern_key("kind");
            let val = layer.intern_value(Value::String("town".to_string()));
            layer.add_feature(FixtureFeature {
                id: Some(1),
                geom_type: fixture_geom_type(&fixture.geom_type),
                geometry: fixture.geometry.clone(),
                tags: vec![(key, val)],
            });

            let encoded = encode_fixture(&layer).expect("valid fixture");
            let parsed = parse_decoded_layers(&encoded).expect("valid fixture");
            assert_eq!(parsed.len(), 1, "fixture {}", fixture.id);
            let fc = to_features(&encoded).expect("valid fixture");
            assert_eq!(fc.features.len(), 1, "fixture {}", fixture.id);
            let got = geometry_name(&fc.features[0].geometry);
            let view = crate::test_support::typed_geometry(
                fixture_geom_type(&fixture.geom_type),
                &fixture.geometry,
            );
            let source_geom = feature_geometry(view.view().kind(), std::iter::once(view.view()));
            assert_eq!(
                got, fixture.expected_geojson_type,
                "fixture {} ({})",
                fixture.id, fixture.description
            );
            assert_eq!(
                fc.features[0].geometry, source_geom,
                "fixture {} ({}) geometry coordinates/rings mismatch",
                fixture.id, fixture.description
            );
        }
    }

    fn decode_fixture_value(tag: &PropertyTagFixture) -> Value {
        match tag.value_type.as_str() {
            "string" => Value::String(tag.value.clone()),
            "double" => Value::Double(
                tag.value
                    .parse::<f64>()
                    .expect("fixture double must parse as f64"),
            ),
            "int" => Value::Int(
                tag.value
                    .parse::<i64>()
                    .expect("fixture int must parse as i64"),
            ),
            "bool" => Value::Bool(
                tag.value
                    .parse::<bool>()
                    .expect("fixture bool must parse as bool"),
            ),
            _ => panic!("unknown fixture value type"),
        }
    }

    fn decoded_property_kind(value: mlt_core::PropValueRef<'_>) -> &'static str {
        match value {
            mlt_core::PropValueRef::Bool(_) => "bool",
            mlt_core::PropValueRef::I8(_)
            | mlt_core::PropValueRef::I32(_)
            | mlt_core::PropValueRef::I64(_) => "i64",
            mlt_core::PropValueRef::U8(_)
            | mlt_core::PropValueRef::U32(_)
            | mlt_core::PropValueRef::U64(_) => "u64",
            mlt_core::PropValueRef::F32(_) => "f32",
            mlt_core::PropValueRef::F64(_) => "f64",
            mlt_core::PropValueRef::Str(_) => "str",
        }
    }

    #[test]
    fn mlt_property_fixtures_roundtrip() {
        let fixtures_json = include_str!("../tests/fixtures/mlt_fixtures/property_fixtures.json");
        let cases: Vec<PropertyFixtureCase> =
            serde_json::from_str(fixtures_json).expect("valid fixture");

        for case in cases {
            let mut layer = FixtureLayer::new("props_fixture");

            for f in &case.features {
                let mut tags = Vec::new();
                for tag in &f.tags {
                    let k = layer.intern_key(&tag.key);
                    let v = layer.intern_value(decode_fixture_value(tag));
                    tags.push((k, v));
                }
                layer.add_feature(FixtureFeature {
                    id: Some(f.id),
                    geom_type: fixture_geom_type(&f.geom_type),
                    geometry: f.geometry.clone(),
                    tags,
                });
            }

            let encoded = encode_fixture(&layer).expect("mlt encode should succeed");
            let parsed = parse_decoded_layers(&encoded).expect("mlt parse should succeed");
            assert_eq!(parsed.len(), 1, "case {}", case.id);
            let mlt_core::Layer::Tag01(l01) = &parsed[0] else {
                panic!("expected tag01 layer, case {}", case.id);
            };

            let expected: BTreeMap<&str, (&str, usize)> = case
                .expected
                .iter()
                .map(|e| (e.key.as_str(), (e.kind.as_str(), e.non_null)))
                .collect();

            let mut decoded: BTreeMap<String, (&'static str, usize)> = BTreeMap::new();
            let mut features = l01.iter_features();
            while let Some(feature) = features.next() {
                let feature = feature.expect("feature should decode");
                for prop in feature.iter_properties() {
                    let name = prop.name().to_string();
                    let kind = decoded_property_kind(prop.value());
                    let entry = decoded.entry(name).or_insert((kind, 0));
                    assert_eq!(entry.0, kind, "case {} property kind changed", case.id);
                    entry.1 += 1;
                }
            }

            let mut seen = 0usize;
            assert_eq!(
                decoded.len(),
                expected.len(),
                "case {} property count",
                case.id
            );
            for (name, (got_kind, got_non_null)) in &decoded {
                if let Some((want_kind, want_non_null)) = expected.get(name.as_str()) {
                    assert_eq!(
                        *got_kind, *want_kind,
                        "case {} property '{}' kind mismatch",
                        case.id, name
                    );
                    assert_eq!(
                        *got_non_null, *want_non_null,
                        "case {} property '{}' non_null mismatch",
                        case.id, name
                    );
                    seen += 1;
                }
            }
            assert_eq!(
                seen,
                expected.len(),
                "case {} did not observe all expected properties",
                case.id
            );
        }
    }

    #[test]
    fn mlt_no_compression_size_guard_vs_mvt() {
        let mut layer = FixtureLayer::new("size_guard");
        let k_kind = layer.intern_key("kind");
        let k_name = layer.intern_key("name");
        let k_rank = layer.intern_key("population");

        for i in 0..64u32 {
            let v_kind = layer.intern_value(Value::String("town".to_string()));
            let v_name = layer.intern_value(Value::String(format!("name_{i}")));
            let v_rank = layer.intern_value(Value::Int(i64::from(i % 10)));
            layer.add_feature(FixtureFeature {
                id: Some(u64::from(i) + 1),
                geom_type: GeomType::Point,
                geometry: vec![9, (i + 1) * 2, (i + 1) * 2],
                tags: vec![(k_kind, v_kind), (k_name, v_name), (k_rank, v_rank)],
            });
        }

        let mlt_bytes = encode_fixture(&layer).expect("mlt encode should succeed");
        let mvt_bytes = crate::mvt::encode_tile(&[&layer]);

        assert!(!mlt_bytes.is_empty());
        assert!(!mvt_bytes.is_empty());
        assert!(
            mlt_bytes.len() <= mvt_bytes.len() * 4,
            "mlt payload unexpectedly large: mlt={} mvt={}",
            mlt_bytes.len(),
            mvt_bytes.len()
        );
    }
}
