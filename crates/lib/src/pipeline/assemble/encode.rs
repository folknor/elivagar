//! Pending tiles to compressed payloads: shared layer preparation, the MVT
//! and MLT encoders, per-zoom compression, and the artifact ocean layer for
//! tiles the artifact owns.

use crate::geometry::line_merge::LineMergeBuffers;
#[cfg(feature = "mlt")]
use crate::mlt;
use crate::mvt;
use crate::shortbread::Layer;
use crate::tile_model::{LayerModel, compile_layer};
use crate::wire_format::FeatureRecord;
use smallvec::SmallVec;

#[cfg(test)]
use super::super::TilePayloadFormat;
use super::super::{PipelineError, TileCompression, TileContract, compression_level_for_zoom};
#[cfg(test)]
use super::RawBatch;
use super::artifact::ArtifactPartitionCtx;
use super::{EncodedTile, LAYER_COUNT, PendingTile};

/// Brotli's I/O buffer size, independent of the tile coordinate grid.
const BROTLI_BUFFER_BYTES: usize = 4096;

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

/// Encode + compress a batch of tiles one after another, as a worker does
/// across its slot. With an artifact, every surviving tile the artifact
/// owns takes its ocean layer before compression.
#[cfg(test)]
pub(super) fn encode_partition_batch(
    batch: &RawBatch,
    contract: TileContract,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
) -> Result<Vec<EncodedTile>, PipelineError> {
    check_contract(contract, artifact)?;
    let mut out = Vec::new();
    for i in 0..batch.len() {
        if let Some(tile) = encode_pending_tile(&batch.tile(i), contract, artifact)? {
            out.push(tile);
        }
    }
    Ok(out)
}

/// Refuse a contract the encoder cannot serve, before any work and for an
/// empty slot alike. The artifact stores MVT + gzip payloads and its run
/// copies are written verbatim beside encoded tiles, so any other contract
/// would mix payload encodings in one archive. Run admission refuses that
/// combination; this refuses it at the encoder too.
pub(super) fn check_contract(
    contract: TileContract,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
) -> Result<(), PipelineError> {
    match contract {
        TileContract::Mvt { compression, .. }
            if artifact.is_some() && compression != TileCompression::Gzip =>
        {
            Err(artifact_contract_error())
        }
        TileContract::Mvt { .. } => Ok(()),
        TileContract::Mlt if artifact.is_some() => Err(artifact_contract_error()),
        #[cfg(feature = "mlt")]
        TileContract::Mlt => Ok(()),
        // Unreachable: run planning refuses MLT without the feature before
        // any work, so reaching this is a program fault. It still fails
        // rather than silently writing MVT under an MLT tile contract.
        #[cfg(not(feature = "mlt"))]
        TileContract::Mlt => Err(PipelineError::internal(
            "tile format mlt requires a build with the `mlt` cargo feature",
        )),
    }
}

/// Encode + compress one pending tile under a contract `check_contract`
/// admitted; `None` when every layer came out empty.
pub(super) fn encode_pending_tile(
    tile: &PendingTile<'_>,
    contract: TileContract,
    artifact: Option<&ArtifactPartitionCtx<'_>>,
) -> Result<Option<EncodedTile>, PipelineError> {
    match contract {
        TileContract::Mvt { compression, level } => {
            encode_tile_mvt(tile, level, compression, artifact)
        }
        #[cfg(feature = "mlt")]
        TileContract::Mlt => encode_tile_mlt(tile),
        #[cfg(not(feature = "mlt"))]
        TileContract::Mlt => Err(PipelineError::internal(
            "tile format mlt requires a build with the `mlt` cargo feature",
        )),
    }
}

fn artifact_contract_error() -> PipelineError {
    PipelineError::internal("the ocean artifact serves only MVT + gzip tiles")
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
    let z = tile.tile_id.zoom();
    let layers = compile_tile(tile)?;
    let non_empty = non_empty_layers_in_tile_order(&layers);
    if non_empty.is_empty() {
        return Ok(None);
    }
    let mut mvt_buf = Vec::new();
    mvt::encode_tile_into(&mut mvt_buf, &non_empty, &mut mvt::EncodeScratch::default());
    // Release the layer models (and their owned merged geometry) before
    // compression; only the computed-ocean fact outlives them.
    let has_computed_ocean = layers[Layer::Ocean as usize].is_some();
    drop(non_empty);
    drop(layers);

    if let Some(artifact) = artifact
        && let Some(run) = artifact.splice_run(tile.tile_id)
    {
        // The producer prunes artifact-owned cells, so computed ocean here
        // means producer and consumer disagree on ownership, and appending
        // would draw the ocean twice. The encoder emits exactly the
        // non-empty layers, so this is the layer the tile would carry.
        if has_computed_ocean {
            let (z, x, y) = tile.tile_id.coord();
            // The layers come from sort records read back from disk, so
            // this is not proof of a program fault.
            return Err(PipelineError::failed(format!(
                "non-band OSM tile {z}/{x}/{y} unexpectedly contains computed ocean"
            )));
        }
        // Ocean is last in tile order, so appending its field keeps the
        // tile's layers in Shortbread order.
        mvt_buf.extend_from_slice(&artifact.ocean_field(run)?);
    }

    // Per-zoom compression: boost low zooms, speed up high zooms.
    //
    // No cache of final uncompressed bytes sits in front of this: a bounded
    // cache keyed by these bytes plus the effective level and codec could
    // let a repeated computed tile skip compression without touching
    // placement, but its hit rate among computed tiles was never shown: the
    // archive's dedup counts mix in artifact run copies, which never reach
    // this point. Reopen on evidence of expensive, nearby computed
    // duplicates in slots that delay publication (reference/performance.md,
    // "The ordered writer is off the critical path").
    let level = compression_level_for_zoom(z, compression_level);
    let compressed = match tile_compression {
        TileCompression::Gzip => crate::archive::gzip_compress(&mvt_buf, level)?,
        TileCompression::Brotli => compress_brotli(&mvt_buf, level)?,
    };
    Ok(Some(EncodedTile {
        tile_id: tile.tile_id,
        compressed,
    }))
}

/// Compresses one tile with a fresh encoder state, deliberately.
///
/// brotli 9 has no supported reset: parameters lock at first use and the
/// `pub` stream fields are not a contract. The cost of a fresh state is its
/// allocations, the multi-MB hasher tables at quality 5 and up. Measured on
/// bygg, denmark locations, assemble only, shapefile ocean (the
/// `brotli` tilegen block against its gzip control `shapefiles`):
/// fresh state assembles in 1.47 s with 4.7 kernel core-s against the gzip
/// control's 0.6, so the allocations are real. A per-thread pool that
/// refills recycled buffers with `T::default()` (byte-identical, tested) was
/// slower, 1.65 s at 2.9x peak RSS: the refill touches whole buffers.
/// Transparent huge pages may explain the fresh kernel cost, but page sizes
/// were not measured. Recycling without the refill would rest on every
/// hasher initializing what it reads, an internal of the dependency.
/// Reopen when a representative brotli workload shows encoder state cost is
/// material; a process-level THP A/B is the first lever, since it keeps the
/// fresh state.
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

pub(super) static EQUAL_ID_CROSS_GROUP_TIES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Both encoders borrow the same layer model from the pending tile.
///
/// Assembly scratch (the line-merge buffers here, the MVT encode scratch
/// and tile buffer in `encode_tile_mvt`) lives for one tile and is NOT
/// pooled per thread, deliberately. A pooled version grew every buffer to
/// the fattest tile each rayon thread ever saw, a measured ~17 GB live
/// plateau on NA locations assemble under every allocator tried; building
/// per tile measured RSS 7.2 -> 1.8 GB on germany assemble-only with wall
/// unchanged. Reuse across the layers of one tile is the only reuse that
/// ever paid. The gzip contexts in `archive::gzip` are per thread, but they
/// are fixed size per level and cannot grow with tile size.
fn compile_tile<'r>(
    tile: &PendingTile<'r>,
) -> Result<[Option<LayerModel<'r>>; LAYER_COUNT], PipelineError> {
    let mut layers = [const { None }; LAYER_COUNT];
    let mut records = tile.features().peekable();
    let mut line_merge = LineMergeBuffers::default();
    while let Some((layer, rank, first)) = records.next() {
        let same_layer = std::iter::from_fn(|| {
            records
                .next_if(|&(next, _, _)| next == layer)
                .map(|(_, rank, data)| (rank, data))
        });
        let records = std::iter::once((rank, first))
            .chain(same_layer)
            .map(|(rank, data)| (rank, FeatureRecord::read_admitted(data)));
        let model =
            compile_layer(layer, records, tile.tile_id.zoom(), &mut line_merge).map_err(|err| {
                let (z, x, y) = tile.tile_id.coord();
                PipelineError::failed(format!("tile {z}/{x}/{y} {layer:?} sort record"))
                    .with_cause(err)
            })?;
        if model.equal_id_cross_group_ties != 0 {
            EQUAL_ID_CROSS_GROUP_TIES.fetch_add(
                model.equal_id_cross_group_ties,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        // Records are key-sorted, so one layer's records are contiguous.
        debug_assert!(layers[layer as usize].is_none(), "{layer:?} split in tile");
        layers[layer as usize] = Some(model);
    }
    Ok(layers)
}

fn non_empty_layers_in_tile_order<'a, 'r>(
    layers: &'a [Option<LayerModel<'r>>],
) -> SmallVec<[&'a LayerModel<'r>; LAYER_COUNT]> {
    // The archived Shortbread order is shared by both encoders.
    Layer::ALL
        .iter()
        .filter_map(|layer| layers[*layer as usize].as_ref())
        .collect()
}

/// Encode one tile as MLT via `mlt_core`. Uncompressed payloads: the MLT
/// tile contract carries `TileDataCompression::None`.
#[cfg(feature = "mlt")]
fn encode_tile_mlt(tile: &PendingTile<'_>) -> Result<Option<EncodedTile>, PipelineError> {
    let layers = compile_tile(tile)?;
    let non_empty = non_empty_layers_in_tile_order(&layers);
    if non_empty.is_empty() {
        return Ok(None);
    }
    let encoded = mlt::encode_tile(&non_empty).map_err(|err| {
        let (z, x, y) = tile.tile_id.coord();
        PipelineError::failed(format!("mlt encode failed for tile {z}/{x}/{y}")).with_cause(err)
    })?;
    Ok(Some(EncodedTile {
        tile_id: tile.tile_id,
        compressed: encoded,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[cfg(feature = "mlt")]
    use crate::shortbread::AttrValue;
    use crate::tiling::{MAX_ZOOM, TileId};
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
                        0,
                        &crate::wire_format::encode_feature_data_with_attrs(
                            1,
                            mvt::GeomType::LineString,
                            &geometry,
                            &[0],
                        ),
                    )
                    .expect("add boundary line");
            }

            let compiled = compile_tile(&batch.tile(0)).expect("compile top-zoom tile");
            let layers = non_empty_layers_in_tile_order(&compiled);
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
            assert_eq!(
                mvt::model_words(layers[0], &layers[0].features()[0]),
                expected
            );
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
                        0,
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
                        0,
                        &crate::wire_format::encode_feature_data_with_attrs(
                            2,
                            mvt::GeomType::Polygon,
                            &polygon,
                            &[0],
                        ),
                    )
                    .unwrap();
            }
            let compiled = compile_tile(&batch.tile(0)).unwrap();
            assert_eq!(non_empty_layers_in_tile_order(&compiled).len(), 2);
            let boundaries = compiled[Layer::Boundaries as usize].as_ref().unwrap();
            assert_eq!(boundaries.features().len(), 1);
            let mut expected = Vec::new();
            if z < 14 {
                mvt::encode_linestring(&mut expected, &[(100, 100), (200, 100), (300, 100)]);
            } else {
                // Two unjoined sub-lines remain in one same-attribute feature.
                expected = vec![9, 200, 200, 10, 200, 0, 9, 0, 0, 10, 200, 0];
            }
            assert_eq!(
                mvt::model_words(boundaries, &boundaries.features()[0]),
                expected
            );
            let ocean = compiled[Layer::Ocean as usize].as_ref().unwrap();
            assert_eq!(ocean.features().len(), 2);
            assert!(
                ocean
                    .features()
                    .iter()
                    .all(|feature| mvt::model_words(ocean, feature) == polygon)
            );
        }
    }

    /// Touching, equal-attribute water lines on different OSM `layer` strata
    /// stay separate features in ascending rank, while the lines sharing a
    /// stratum still merge.
    #[test]
    fn water_lines_keep_layer_tag_strata_apart_and_in_order() {
        let attrs = vec![(
            "kind",
            crate::shortbread::AttrValue::Str(std::borrow::Cow::Borrowed("river")),
            0,
        )];
        let line = |id: u64, coords: &[(i32, i32)]| {
            let mut geometry = Vec::new();
            mvt::encode_linestring(&mut geometry, coords);
            crate::wire_format::encode_feature_data(
                id,
                mvt::GeomType::LineString,
                &geometry,
                &attrs,
                14,
            )
        };
        let below = crate::shortbread::layer_tag_rank(Some("-1"));
        let ground = crate::shortbread::layer_tag_rank(None);
        let mut batch = RawBatch::default();
        batch.begin_tile(TileId::at(13, 0, 0)).expect("open tile");
        // Records arrive in sort-key order: the lower stratum first.
        for (id, rank, coords) in [
            (1, below, [(100, 100), (200, 100)]),
            (2, ground, [(200, 100), (300, 100)]),
            (3, ground, [(300, 100), (400, 100)]),
        ] {
            batch
                .push_feature(Layer::WaterLines, rank, &line(id, &coords))
                .expect("push water line");
        }
        let compiled = compile_tile(&batch.tile(0)).expect("compile tile");
        let water = compiled[Layer::WaterLines as usize]
            .as_ref()
            .expect("water_lines layer");
        let words: Vec<Vec<u32>> = water
            .features()
            .iter()
            .map(|feature| mvt::model_words(water, feature))
            .collect();
        let mut first = Vec::new();
        mvt::encode_linestring(&mut first, &[(100, 100), (200, 100)]);
        let mut merged = Vec::new();
        mvt::encode_linestring(&mut merged, &[(200, 100), (300, 100), (400, 100)]);
        assert_eq!(words, [first, merged]);
    }

    /// Streets carry the elevation-major z-order as their rank, and below
    /// z11, where link, tunnel and bridge are not emitted, records of equal
    /// attributes but different ranks stay separate features in ascending
    /// rank: a link does not absorb its touching parent, and a bridge does
    /// not merge back into the ground road it touches. A `layer=0` bridge
    /// ties a `layer=1` road on elevation and the higher class paints above.
    #[test]
    fn streets_keep_z_order_ranks_apart_and_in_order() {
        use crate::shortbread::StreetClass::{Motorway, Residential};
        let line = |id: u64, kind: &'static str, coords: &[(i32, i32)]| {
            let attrs = vec![(
                "kind",
                crate::shortbread::AttrValue::Str(std::borrow::Cow::Borrowed(kind)),
                0,
            )];
            let mut geometry = Vec::new();
            mvt::encode_linestring(&mut geometry, coords);
            crate::wire_format::encode_feature_data(
                id,
                mvt::GeomType::LineString,
                &geometry,
                &attrs,
                10,
            )
        };
        let link = Motorway.paint_rank(0, true, false, false);
        let ground = Motorway.paint_rank(0, false, false, false);
        let raised = Residential.paint_rank(1, false, false, false);
        let bridge = Motorway.paint_rank(0, false, false, true);
        assert!(link < ground && ground < raised && raised < bridge);
        let mut batch = RawBatch::default();
        batch.begin_tile(TileId::at(10, 0, 0)).expect("open tile");
        // Records arrive in sort-key order.
        let rows = [
            (1, link, "motorway", [(100, 100), (200, 100)]),
            (2, ground, "motorway", [(200, 100), (300, 100)]),
            (3, raised, "residential", [(250, 0), (250, 200)]),
            (4, bridge, "motorway", [(300, 100), (400, 100)]),
        ];
        for (id, rank, kind, coords) in rows {
            batch
                .push_feature(Layer::Streets, rank, &line(id, kind, &coords))
                .expect("push street");
        }
        let compiled = compile_tile(&batch.tile(0)).expect("compile tile");
        let streets = compiled[Layer::Streets as usize]
            .as_ref()
            .expect("streets layer");
        let words: Vec<Vec<u32>> = streets
            .features()
            .iter()
            .map(|feature| mvt::model_words(streets, feature))
            .collect();
        let expected: Vec<Vec<u32>> = rows
            .iter()
            .map(|(_, _, _, coords)| {
                let mut geometry = Vec::new();
                mvt::encode_linestring(&mut geometry, coords);
                geometry
            })
            .collect();
        assert_eq!(words, expected);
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
                0,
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
                0,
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

        let compiled = compile_tile(&tile.tile(0)).expect("compile layers");
        let non_empty = non_empty_layers_in_tile_order(&compiled);
        let model = mlt::build_tile_model(&non_empty);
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
        model_sorted.sort_by(|a, b| a.name.cmp(b.name));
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
            let mut model_keys: Vec<&str> = ml.columns.iter().map(|c| c.key).collect();
            model_keys.sort();
            let mut mvt_keys: Vec<&str> = mvt.keys.clone();
            mvt_keys.sort();
            assert_eq!(model_keys, mvt_keys, "property key mismatch in {}", ml.name);
        }
    }
}
