//! Pending tiles to compressed payloads: shared layer preparation, the MVT
//! and MLT encoders, per-zoom compression, and the artifact ocean layer for
//! tiles the artifact owns.

#[cfg(feature = "mlt")]
use crate::mlt;
use crate::mvt;
use crate::shortbread::Layer;
use crate::tile_model::{Feature, LayerBuilder, LineMergeScratch, MergeScratch, Value};
use crate::tiling::MAX_ZOOM;
use crate::wire_format::{FeatureRecord, RecordDecodeError, RecordValue};

#[cfg(test)]
use super::super::TilePayloadFormat;
use super::super::{PipelineError, TileCompression, TileContract, compression_level_for_zoom};
use super::artifact::ArtifactPartitionCtx;
use super::{EncodedTile, LAYER_COUNT, PendingTile, RawBatch};

/// Brotli's I/O buffer size, independent of the tile coordinate grid.
const BROTLI_BUFFER_BYTES: usize = 4096;

/// Assembly state for exactly one tile, built per tile and dropped with it.
///
/// NOT pooled per thread, deliberately. The pooled version grew every buffer
/// to the fattest tile each rayon thread ever saw - geometry pools,
/// LayerBuilder feature and interning storage, merge scratch - summing to a
/// measured ~17 GB live plateau on NA locations assemble (identical under
/// mimalloc, glibc and jemalloc: live, not allocator retention). Rebuilding
/// per tile measured RSS 7.2 -> 1.8 GB on germany assemble-only with wall
/// unchanged (21.6s both ways). The scratches here are still reused across
/// the layers of one tile, which is the only reuse that ever paid.
pub(in crate::pipeline) struct AssemblyScratch {
    pub(in crate::pipeline) encode_scratch: mvt::EncodeScratch,
    pub(in crate::pipeline) merge_scratch: MergeScratch,
    pub(in crate::pipeline) line_merge_scratch: LineMergeScratch,
    pub(in crate::pipeline) mvt_buf: Vec<u8>,
    pub(in crate::pipeline) layers: [Option<LayerBuilder>; LAYER_COUNT],
}

impl AssemblyScratch {
    pub(in crate::pipeline) fn new() -> Self {
        AssemblyScratch {
            encode_scratch: mvt::EncodeScratch::new(),
            merge_scratch: MergeScratch::new(),
            line_merge_scratch: LineMergeScratch::new(),
            mvt_buf: Vec::new(),
            layers: [const { None }; LAYER_COUNT],
        }
    }
}

/// Encode + compress a batch of tiles with no ocean artifact.
#[cfg(test)]
pub(in crate::pipeline) fn encode_tile_batch(
    batch: &RawBatch,
    compression_level: u32,
    tile_format: TilePayloadFormat,
    tile_compression: TileCompression,
) -> Result<Vec<EncodedTile>, PipelineError> {
    encode_partition_batch(
        batch,
        TileContract::from_fields(tile_format, tile_compression, compression_level),
        None,
    )
}

/// Encode + compress a batch of tiles in parallel using rayon. With an
/// artifact, every surviving tile the artifact owns takes its ocean layer
/// before compression.
#[hotpath::measure]
pub(super) fn encode_partition_batch(
    batch: &RawBatch,
    contract: TileContract,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
) -> Result<Vec<EncodedTile>, PipelineError> {
    match contract {
        TileContract::Mvt { compression, level } => {
            // The artifact stores MVT + gzip payloads and its run copies are
            // written verbatim beside these tiles, so any other contract
            // would mix payload encodings in one archive. Run admission
            // refuses that combination; this refuses it at the encoder too,
            // before any work and for an empty batch alike.
            if artifact.is_some() && compression != TileCompression::Gzip {
                return Err(artifact_contract_error());
            }
            encode_tile_batch_mvt(batch, level, compression, artifact)
        }
        TileContract::Mlt if artifact.is_some() => Err(artifact_contract_error()),
        #[cfg(feature = "mlt")]
        TileContract::Mlt => encode_tile_batch_mlt(batch),
        // Unreachable: run planning refuses MLT without the feature before
        // any work, so reaching this is a program fault. It still fails
        // rather than silently writing MVT under an MLT tile contract.
        #[cfg(not(feature = "mlt"))]
        TileContract::Mlt => Err(PipelineError::internal(
            "tile format mlt requires a build with the `mlt` cargo feature",
        )),
    }
}

fn artifact_contract_error() -> PipelineError {
    PipelineError::internal("the ocean artifact serves only MVT + gzip tiles")
}

/// Encode + compress a batch of MVT tiles in parallel using rayon.
#[hotpath::measure]
fn encode_tile_batch_mvt(
    batch: &RawBatch,
    compression_level: u32,
    tile_compression: TileCompression,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
) -> Result<Vec<EncodedTile>, PipelineError> {
    use rayon::prelude::*;

    let results: Vec<Result<Option<EncodedTile>, PipelineError>> = (0..batch.len())
        .into_par_iter()
        .map(|i| {
            encode_tile_mvt(
                &batch.tile(i),
                compression_level,
                tile_compression,
                artifact,
            )
        })
        .collect();

    let mut out = Vec::with_capacity(results.len());
    for result in results {
        if let Some(tile) = result? {
            out.push(tile);
        }
    }
    Ok(out)
}

/// One MVT tile. Survival is settled on the OSM content alone, before any
/// artifact bytes are read: a tile that encodes to nothing reserves no
/// address, and the artifact planner copies the artifact's payload there
/// untouched.
fn encode_tile_mvt(
    tile: &PendingTile<'_>,
    compression_level: u32,
    tile_compression: TileCompression,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
) -> Result<Option<EncodedTile>, PipelineError> {
    let mut scratch = AssemblyScratch::new();
    let s = &mut scratch;

    let z = tile.tile_id.zoom();
    prepare_tile_layers(s, tile)?;
    // Borrow only the layer field so encoding can use its own buffers.
    let non_empty = non_empty_layers_in_tile_order(&s.layers);
    if non_empty.is_empty() {
        return Ok(None);
    }
    mvt::encode_tile_into(&mut s.mvt_buf, &non_empty, &mut s.encode_scratch);
    if s.mvt_buf.is_empty() {
        return Ok(None);
    }

    if let Some(artifact) = artifact
        && let Some(run) = artifact.splice_run(tile.tile_id)
    {
        // The producer prunes artifact-owned cells, so computed ocean here
        // means producer and consumer disagree on ownership, and appending
        // would draw the ocean twice. The encoder emits exactly the
        // non-empty builders, so this is the layer the tile would carry.
        if s.layers[Layer::Ocean as usize]
            .as_ref()
            .is_some_and(|layer| !layer.is_empty())
        {
            let (z, x, y) = tile.tile_id.coord();
            // The builders come from sort records read back from disk, so
            // this is not proof of a program fault.
            return Err(PipelineError::failed(format!(
                "non-band OSM tile {z}/{x}/{y} unexpectedly contains computed ocean"
            )));
        }
        // Ocean is last in tile order, so appending its field keeps the
        // tile's layers in Shortbread order.
        s.mvt_buf.extend_from_slice(&artifact.ocean_field(run)?);
    }

    // Per-zoom compression: boost low zooms, speed up high zooms.
    let level = compression_level_for_zoom(z, compression_level);
    let compressed = match tile_compression {
        TileCompression::Gzip => {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
            std::io::Write::write_all(&mut encoder, &s.mvt_buf)?;
            encoder.finish()?
        }
        TileCompression::Brotli => compress_brotli(&s.mvt_buf, level)?,
    };
    Ok(Some(EncodedTile {
        tile_id: tile.tile_id,
        compressed,
    }))
}

fn compress_brotli(input: &[u8], level: u32) -> std::io::Result<Vec<u8>> {
    use brotli::enc::StandardAlloc;
    use brotli::enc::encode::{
        BrotliEncoderDestroyInstance, BrotliEncoderOperation, BrotliEncoderParameter,
        BrotliEncoderStateStruct,
    };
    use brotli::enc::interface::{
        InputPair, InputReferenceMut, PredictionModeContextMap, StaticCommand,
    };

    let mut encoder = BrotliEncoderStateStruct::new(StandardAlloc::default());
    encoder.set_parameter(BrotliEncoderParameter::BROTLI_PARAM_QUALITY, level);
    encoder.set_parameter(BrotliEncoderParameter::BROTLI_PARAM_LGWIN, 22);
    let mut ignore_metablock = |_: &mut PredictionModeContextMap<InputReferenceMut>,
                                _: &mut [StaticCommand],
                                _: InputPair,
                                _: &mut StandardAlloc| ();
    let mut buffer = [0; BROTLI_BUFFER_BYTES];
    let mut compressed = Vec::new();
    let mut total_out = Some(0);

    // Match CompressorWriter's PROCESS calls followed by FINISH. Its Drop
    // and into_inner both discard FINISH errors.
    let mut available_in = input.len();
    let mut input_offset = 0;
    let result = loop {
        let (operation, input, stage) = if available_in == 0 {
            input_offset = 0;
            (
                BrotliEncoderOperation::BROTLI_OPERATION_FINISH,
                &[][..],
                "FINISH",
            )
        } else {
            (
                BrotliEncoderOperation::BROTLI_OPERATION_PROCESS,
                input,
                "PROCESS",
            )
        };
        let mut available_out = buffer.len();
        let mut output_offset = 0;
        if !encoder.compress_stream(
            operation,
            &mut available_in,
            input,
            &mut input_offset,
            &mut available_out,
            &mut buffer,
            &mut output_offset,
            &mut total_out,
            &mut ignore_metablock,
        ) {
            break Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Brotli encoder failed during {stage}"),
            ));
        }
        compressed.extend_from_slice(&buffer[..output_offset]);
        if encoder.is_finished() {
            break Ok(compressed);
        }
    };
    BrotliEncoderDestroyInstance(&mut encoder);
    result
}

impl LayerBuilder {
    /// Decode and intern a sort record in wire order. On error assembly
    /// discards the tile, including any keys or values interned so far.
    #[hotpath::measure]
    pub(crate) fn add_sort_record(&mut self, data: &[u8]) -> Result<(), RecordDecodeError> {
        let record = FeatureRecord::read(data)?;
        let mut geometry = vec![0_u32; record.geom.len()];
        let geom_bytes = record.geom.as_flattened();
        // SAFETY: The sort codec requires little-endian. The geometry view
        // and this Vec have the same byte length, and their storage is disjoint.
        #[allow(unsafe_code)]
        unsafe {
            std::ptr::copy_nonoverlapping(
                geom_bytes.as_ptr(),
                geometry.as_mut_ptr().cast::<u8>(),
                geom_bytes.len(),
            );
        }

        let mut tags = Vec::with_capacity(record.attrs.count());
        record.attrs.try_for_each(|key, value| {
            let vi = match value {
                RecordValue::String(s) => self.intern_string_value(s),
                RecordValue::Int(i) => self.intern_value(Value::Int(i)),
                RecordValue::Bool(b) => self.intern_value(Value::Bool(b)),
                RecordValue::Float(f) => self.intern_value(Value::Double(f)),
            };
            let ki = self.intern_key(key.name());
            tags.push((ki, vi));
        })?;
        self.add_feature(Feature {
            id: Some(record.id),
            geom_type: record.geom_type,
            geometry,
            tags,
        });
        Ok(())
    }
}

/// Both encoders consume this stage so format selection cannot change the
/// geometry merge policy.
fn prepare_tile_layers(
    s: &mut AssemblyScratch,
    tile: &PendingTile<'_>,
) -> Result<(), PipelineError> {
    for (layer, data) in tile.features() {
        get_or_create_layer(&mut s.layers, usize::from(layer as u8))
            .add_sort_record(data)
            .map_err(|err| {
                let (z, x, y) = tile.tile_id.coord();
                // Read back from chunk files: persisted state, not proof of a
                // program fault, so unclassified.
                PipelineError::failed(format!("tile {z}/{x}/{y} {layer:?} sort record"))
                    .with_cause(err)
            })?;
    }

    for (li, layer) in s.layers.iter_mut().enumerate() {
        // Preserve the existing MVT ocean feature layout: it is also stored
        // in the durable world artifact. Removing this exclusion changes
        // those bytes and requires an OCEAN_POLICY_VERSION bump in ocean/policy.rs
        // and an artifact rebuild. This is a compatibility constraint, not
        // a topology requirement: the merger concatenates complete polygons,
        // and MapLibre's 500-ring cap applies per polygon, not per feature.
        if li == Layer::Ocean as usize {
            continue;
        }
        if let Some(lb) = layer.as_mut() {
            lb.merge_same_attr_geometries(&mut s.merge_scratch);
        }
    }

    // Cap sub-lines at every zoom. Only join through degree-2 endpoints
    // below top zoom, with the same clip-boundary protection in both formats.
    for lb in s.layers.iter_mut().flatten() {
        if tile.tile_id.zoom() < MAX_ZOOM {
            lb.merge_connected_lines(&mut s.line_merge_scratch);
        } else {
            lb.split_oversized_lines(&mut s.line_merge_scratch);
        }
    }
    Ok(())
}

/// Build non-empty per-layer builders for the MLT encoder and model tests.
#[cfg(any(feature = "mlt", test))]
pub(in crate::pipeline) fn prepare_non_empty_layers<'a>(
    s: &'a mut AssemblyScratch,
    tile: &PendingTile<'_>,
) -> Result<Vec<&'a LayerBuilder>, PipelineError> {
    prepare_tile_layers(s, tile)?;
    Ok(non_empty_layers_in_tile_order(&s.layers))
}

fn non_empty_layers_in_tile_order(layers: &[Option<LayerBuilder>]) -> Vec<&LayerBuilder> {
    // Layer::ALL is the explicit archived tile order, shared by the MVT and
    // MLT encoders. The array slots remain keyed by the layer's wire ID.
    Layer::ALL
        .iter()
        .filter_map(|layer| layers.get(*layer as usize).and_then(Option::as_ref))
        .filter(|layer| !layer.is_empty())
        .collect()
}

/// Encode a batch of tiles as MLT via `mlt_core`. Uncompressed payloads: the
/// MLT tile contract carries `TileDataCompression::None`.
#[cfg(feature = "mlt")]
#[hotpath::measure]
fn encode_tile_batch_mlt(batch: &RawBatch) -> Result<Vec<EncodedTile>, PipelineError> {
    use rayon::prelude::*;

    let results: Vec<Result<Option<EncodedTile>, PipelineError>> = (0..batch.len())
        .into_par_iter()
        .map(|i| {
            let tile = batch.tile(i);
            let mut scratch = AssemblyScratch::new();
            let non_empty = prepare_non_empty_layers(&mut scratch, &tile)?;
            if non_empty.is_empty() {
                return Ok(None);
            }
            let encoded = mlt::encode_tile(&non_empty).map_err(|err| {
                let (z, x, y) = tile.tile_id.coord();
                PipelineError::failed(format!("mlt encode failed for tile {z}/{x}/{y}"))
                    .with_cause(err)
            })?;
            Ok(Some(EncodedTile {
                tile_id: tile.tile_id,
                compressed: encoded,
            }))
        })
        .collect();

    let mut out = Vec::new();
    for item in results {
        if let Some(tile) = item? {
            out.push(tile);
        }
    }
    Ok(out)
}

/// Get or create a LayerBuilder at the given index.
fn get_or_create_layer(layers: &mut [Option<LayerBuilder>], idx: usize) -> &mut LayerBuilder {
    if layers[idx].is_none() {
        layers[idx] = Some(LayerBuilder::new(Layer::ALL[idx].name()));
    }
    layers[idx].as_mut().expect("just inserted")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[cfg(feature = "mlt")]
    use crate::shortbread::AttrValue;
    use crate::tiling::TileId;
    #[cfg(feature = "mlt")]
    use flate2::read::GzDecoder;
    #[cfg(feature = "mlt")]
    use std::{borrow::Cow, io::Read};

    #[test]
    fn explicit_brotli_finish_preserves_writer_bytes() {
        let data: Vec<_> = (0..=u8::MAX).cycle().take(128 * 1024).collect();
        for input in [&[][..], b"tile payload".as_slice(), data.as_slice()] {
            for level in [0, 6, 9, 10, 11] {
                let mut writer =
                    brotli::CompressorWriter::new(Vec::new(), BROTLI_BUFFER_BYTES, level, 22);
                std::io::Write::write_all(&mut writer, input).expect("write reference input");
                assert_eq!(
                    compress_brotli(input, level).expect("finish Brotli stream"),
                    writer.into_inner()
                );
            }
        }
    }

    #[test]
    fn top_zoom_splits_oversized_sub_lines_without_joining() {
        let cap = crate::geometry::line_merge::MAX_LINE_VERTICES;
        let points: Vec<_> = (0..=i32::try_from(cap).expect("vertex cap fits i32"))
            .map(|i| (100 + i % 2, 100 + i / 2))
            .collect();
        for len in [cap - 1, cap, cap + 1] {
            let mut batch = RawBatch::default();
            batch
                .begin_tile(TileId::at(MAX_ZOOM, 0, 0))
                .expect("begin top-zoom tile");
            let (x, y) = points[len - 1];
            for coords in [&points[..len], &[(x, y), (x + 1, y)]] {
                let mut geometry = Vec::new();
                mvt::encode_linestring(&mut geometry, coords);
                batch
                    .push_feature(
                        Layer::Boundaries,
                        &crate::wire_format::encode_feature_data_with_attrs(
                            1,
                            mvt::GeomType::LineString,
                            &geometry,
                            &[0],
                        ),
                    )
                    .expect("add boundary line");
            }

            let mut scratch = AssemblyScratch::new();
            let layers = prepare_non_empty_layers(&mut scratch, &batch.tile(0))
                .expect("prepare top-zoom tile");
            assert_eq!(layers[0].features().len(), 1);
            let mut expected = Vec::new();
            mvt::encode_linestring(&mut expected, &points[..len.min(cap)]);
            if len > cap {
                // Start at the shared vertex, then encode the final edge.
                let (split_x, split_y) = points[cap - 1];
                let mut tail = Vec::new();
                mvt::encode_linestring(&mut tail, &[(0, 0), (x - split_x, y - split_y)]);
                expected.extend(tail);
            }
            // The short line retains its own MoveTo and one edge to the right.
            expected.extend([9, 0, 0, 10, 2, 0]);
            assert_eq!(layers[0].features()[0].geometry, expected);
        }
    }

    #[test]
    fn shared_preparation_preserves_ocean_and_line_zoom_policy() {
        for z in [13, 14] {
            let mut batch = RawBatch::default();
            batch.begin_tile(TileId::at(z, 0, 0)).unwrap();
            for coords in [[(100, 100), (200, 100)], [(200, 100), (300, 100)]] {
                let mut geometry = Vec::new();
                mvt::encode_linestring(&mut geometry, &coords);
                batch
                    .push_feature(
                        Layer::Boundaries,
                        &crate::wire_format::encode_feature_data_with_attrs(
                            1,
                            mvt::GeomType::LineString,
                            &geometry,
                            &[0],
                        ),
                    )
                    .unwrap();
            }
            let mut polygon = Vec::new();
            mvt::encode_polygon(
                &mut polygon,
                &[&[(100, 100), (200, 100), (200, 200), (100, 100)]],
            );
            for _ in 0..2 {
                batch
                    .push_feature(
                        Layer::Ocean,
                        &crate::wire_format::encode_feature_data_with_attrs(
                            2,
                            mvt::GeomType::Polygon,
                            &polygon,
                            &[0],
                        ),
                    )
                    .unwrap();
            }
            let mut scratch = AssemblyScratch::new();
            let layers = prepare_non_empty_layers(&mut scratch, &batch.tile(0)).unwrap();
            assert_eq!(layers.len(), 2);
            let boundaries = scratch.layers[Layer::Boundaries as usize].as_ref().unwrap();
            assert_eq!(boundaries.features().len(), 1);
            let mut expected = Vec::new();
            if z < 14 {
                mvt::encode_linestring(&mut expected, &[(100, 100), (200, 100), (300, 100)]);
            } else {
                // Two unjoined sub-lines remain in one same-attribute feature.
                expected = vec![9, 200, 200, 10, 200, 0, 9, 0, 0, 10, 200, 0];
            }
            assert_eq!(boundaries.features()[0].geometry, expected);
            let ocean = scratch.layers[Layer::Ocean as usize].as_ref().unwrap();
            assert_eq!(ocean.features().len(), 2);
            assert!(
                ocean
                    .features()
                    .iter()
                    .all(|feature| feature.geometry == polygon)
            );
        }
    }

    /// Fixture for the MLT/MVT layer-model parity test.
    #[cfg(feature = "mlt")]
    fn parity_pending_tile(tile_id: TileId) -> RawBatch {
        let point_attrs = vec![("kind", AttrValue::Str(Cow::Borrowed("city")), 0)];
        let line_attrs = vec![("kind", AttrValue::Str(Cow::Borrowed("residential")), 0)];

        let mut batch = RawBatch::default();
        batch.begin_tile(tile_id).expect("open tile");
        batch
            .push_feature(
                Layer::Pois,
                &crate::wire_format::encode_feature_data(
                    11,
                    mvt::GeomType::Point,
                    &[9, 0, 0],
                    &point_attrs,
                    14,
                ),
            )
            .expect("push feature");
        batch
            .push_feature(
                Layer::Streets,
                &crate::wire_format::encode_feature_data(
                    21,
                    mvt::GeomType::LineString,
                    &[9, 4, 4, 18, 0, 16, 16, 0],
                    &line_attrs,
                    14,
                ),
            )
            .expect("push feature");
        batch
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn encode_tile_batch_mlt_empty_batch_is_empty() {
        match encode_tile_batch(
            &RawBatch::default(),
            6,
            TilePayloadFormat::Mlt,
            TileCompression::Gzip,
        ) {
            Ok(encoded) => assert!(encoded.is_empty(), "empty batches should remain empty"),
            Err(err) => panic!("empty mlt batch should not fail: {err}"),
        }
    }

    #[test]
    fn encode_tile_batch_mvt_empty_batch_is_empty() {
        let encoded = encode_tile_batch(
            &RawBatch::default(),
            6,
            TilePayloadFormat::Mvt,
            TileCompression::Gzip,
        )
        .expect("mvt format should encode successfully");
        assert!(encoded.is_empty());
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn encode_tile_batch_mlt_empty_tile_encodes_to_no_output() {
        let mut tile = RawBatch::default();
        tile.begin_tile(TileId::at(3, 4, 5)).expect("open tile");
        match encode_tile_batch(&tile, 6, TilePayloadFormat::Mlt, TileCompression::Gzip) {
            Ok(encoded) => assert!(encoded.is_empty(), "empty tiles should be skipped"),
            Err(err) => panic!("mlt format should not fail for empty tile: {err}"),
        }
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn shared_layer_prep_model_matches_mvt_layer_assembly() {
        let tile_id = TileId::at(4, 8, 9);
        let tile = parity_pending_tile(tile_id);

        let mut scratch = AssemblyScratch::new();
        let non_empty =
            prepare_non_empty_layers(&mut scratch, &tile.tile(0)).expect("prepare layers");
        let model = mlt::build_tile_model(&non_empty).expect("schema properties");
        let mvt_encoded = encode_tile_batch(
            &parity_pending_tile(tile_id),
            6,
            TilePayloadFormat::Mvt,
            TileCompression::Gzip,
        )
        .expect("mvt batch encode should succeed");
        assert_eq!(mvt_encoded.len(), 1, "expected one encoded mvt tile");

        let mut decoder = GzDecoder::new(mvt_encoded[0].compressed.as_slice());
        let mut raw = Vec::new();
        decoder.read_to_end(&mut raw).expect("gunzip mvt tile");
        let mvt_layers =
            crate::mvt::message::parse_tile(&raw, crate::tile_detail::Strictness::Strict)
                .expect("decode mvt layers");

        assert_eq!(
            model.layers.len(),
            mvt_layers.len(),
            "layer count mismatch between prep model and MVT"
        );

        let mut model_sorted: Vec<_> = model.layers.iter().collect();
        model_sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let mut mvt_sorted: Vec<_> = mvt_layers.iter().collect();
        mvt_sorted.sort_by(|a, b| a.name.cmp(b.name));

        for (ml, mvt) in model_sorted.iter().zip(mvt_sorted.iter()) {
            assert_eq!(ml.name, mvt.name, "layer name mismatch");
            assert_eq!(
                ml.feature_count,
                mvt.features.len(),
                "feature count mismatch in {}",
                ml.name
            );
            let geom_types: Vec<u8> = mvt
                .features
                .iter()
                .map(|bytes| {
                    crate::mvt::message::parse_feature(
                        bytes,
                        crate::tile_detail::Strictness::Strict,
                    )
                    .expect("decode mvt feature")
                    .geom_type
                })
                .collect();
            let count = |t: u8| geom_types.iter().filter(|&&g| g == t).count();
            assert_eq!(
                ml.geometry_mix.points,
                count(1),
                "point count mismatch in {}",
                ml.name
            );
            assert_eq!(
                ml.geometry_mix.lines,
                count(2),
                "line count mismatch in {}",
                ml.name
            );
            assert_eq!(
                ml.geometry_mix.polygons,
                count(3),
                "polygon count mismatch in {}",
                ml.name
            );
            let mut model_keys: Vec<&str> = ml.columns.iter().map(|c| c.key.as_str()).collect();
            model_keys.sort();
            let mut mvt_keys: Vec<&str> = mvt.keys.clone();
            mvt_keys.sort();
            assert_eq!(model_keys, mvt_keys, "property key mismatch in {}", ml.name);
        }
    }
}
