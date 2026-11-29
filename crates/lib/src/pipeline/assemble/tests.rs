use super::*;
#[cfg(feature = "mlt")]
use crate::TilePayloadFormat;
use crate::geometry::projection::MercBbox;
use crate::mvt;
use crate::pipeline::{OceanMode, RunPlan};
use crate::shortbread::AttrValue;
use crate::sort::{FeatureOrder, SortRecord};
use crate::test_support::{test_resources, write_synthetic_pbf};
use pbfhogg::block_builder::HeaderBuilder;
use pbfhogg::writer::Compression as PbfCompression;
use std::borrow::Cow;

fn one_tile_sort_reader(chunks_dir: &std::path::Path) -> sort::SortReader<FeatureOrder> {
    let mut writer =
        sort::SortWriter::<FeatureOrder>::new(chunks_dir, 1024, sort::ChunkCompression::None)
            .expect("create sort writer");
    let attrs = [("kind", AttrValue::Str(Cow::Borrowed("city")), 0)];
    let feature =
        crate::wire_format::encode_feature_data(1, mvt::GeomType::Point, &[9, 0, 0], &attrs, 14);
    writer
        .push(SortRecord {
            key: sort::SortKey::new(TileId::at(0, 0, 0), Layer::Pois, 0),
            data: feature,
        })
        .expect("push sort record");
    writer.finish().expect("finish sort writer")
}

#[test]
fn tile_features_ordered_by_paint_rank() {
    let dir = tempfile::tempdir().expect("create sort directory");
    // A one-record budget forces each adversarial producer append into a separate
    // chunk, so this exercises both chunk sorting and the k-way merge.
    let mut writer =
        sort::SortWriter::<FeatureOrder>::new(dir.path(), 1, sort::ChunkCompression::None)
            .expect("create sort writer");
    let tile_id = TileId::at(10, 1, 1);
    let ranks = [5u16, 0, 3, 2];
    for (osm_id, rank) in ranks.into_iter().enumerate() {
        let osm_id = u8::try_from(osm_id).expect("test id fits in u8");
        writer
            .push(SortRecord {
                key: sort::SortKey::new(tile_id, Layer::Land, rank),
                data: crate::wire_format::encode_feature_data(
                    u64::from(osm_id),
                    mvt::GeomType::Point,
                    &[9, 0, 0],
                    &[],
                    14,
                ),
            })
            .expect("push rank-tagged record");
    }
    let mut reader = writer.finish().expect("finish sort writer");
    let mut grouped = RawBatch::default();
    grouped.begin_tile(tile_id).expect("open tile");
    let mut observed = Vec::new();
    for partition in reader.take_partitions() {
        let mut reader = sort::SortPartitionReader::<FeatureOrder>::open(
            &partition,
            sort::ChunkCompression::None,
        )
        .expect("open sort partition");
        while let Some(record) = reader.next().expect("read sorted record") {
            assert_eq!(record.key.tile(), tile_id);
            assert_eq!(record.key.layer(), Some(Layer::Land));
            observed.push(record.key.rank());
            grouped
                .push_feature(Layer::Land, record.key.rank(), &record.data)
                .expect("push feature");
        }
    }
    assert_eq!(observed, [0, 2, 3, 5]);
    let batched: Vec<u16> = grouped
        .tile(0)
        .features()
        .map(|(_, rank, _)| rank)
        .collect();
    assert_eq!(batched, observed);
}

fn write_assembly_pbf(path: &std::path::Path) {
    write_synthetic_pbf(path, PbfCompression::default(), HeaderBuilder::new(), []);
}

#[test]
#[allow(clippy::too_many_lines)]
fn tileset_assembly_requires_consistent_provenance_and_preserves_extract_header_bounds() {
    use crate::geometry::projection::{Point, unproject};
    let dir = tempfile::Builder::new()
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("create tempdir");
    let mut config = TilegenConfig {
        pbf_path: dir.path().join("input.osm.pbf"),
        output_path: dir.path().join("bounds.pmtiles"),
        tmp_dir: dir.path().join("scratch"),
        ..TilegenConfig::for_test()
    };
    write_assembly_pbf(&config.pbf_path);
    let identity = crate::provenance::hash_file(&config.pbf_path).expect("hash PBF");
    let bounds = MercBbox {
        min_x: 0.5,
        min_y: 0.25,
        max_x: 0.6,
        max_y: 0.5,
    };
    let mut sort_reader = one_tile_sort_reader(&dir.path().join("chunks"));
    let provenance = || TilesetProvenance {
        input_identity: identity,
        effective: None,
        resumed_from: None,
        ocean_mode: OceanMode::None,
        low_zoom_source: None,
    };
    // The identity is a required field, so only the name can be missing.
    let pbf_path = std::mem::take(&mut config.pbf_path);
    let Err(error) = RunPlan::resolve(&config) else {
        panic!("ordinary assembly needs an input name");
    };
    assert!(error.to_string().contains("input PBF path"));
    assert_eq!(error.kind(), crate::ErrorKind::Config);
    config.pbf_path = pbf_path;
    // Ocean facts must agree: computed-ocean low-zoom source without ocean
    // is refused at construction.
    let mismatched = TilesetProvenance {
        low_zoom_source: Some(crate::provenance::ActiveLowZoomSource::Full),
        ..provenance()
    };
    assert!(
        AssembleSpec::tileset(
            &RunPlan::resolve(&config).expect("resolve plan"),
            bounds,
            None,
            mismatched
        )
        .is_err()
    );
    phase_assemble_with_ocean(
        &mut sort_reader,
        AssembleSpec::tileset(
            &RunPlan::resolve(&config).expect("resolve plan"),
            bounds,
            None,
            provenance(),
        )
        .expect("spec"),
        &test_resources(&config),
    )
    .expect("assemble extract");
    let reader = crate::archive::Archive::open(&config.output_path).expect("open");
    let header = reader.header();
    let (west, south) = unproject(&Point::new(bounds.min_x, bounds.max_y));
    let (east, north) = unproject(&Point::new(bounds.max_x, bounds.min_y));
    for (actual, value) in [
        (header.bounds.west, west),
        (header.bounds.south, south),
        (header.bounds.east, east),
        (header.bounds.north, north),
        (header.center.lon, (west + east) * 0.5),
        (header.center.lat, (south + north) * 0.5),
    ] {
        assert!((crate::archive::header::e7_to_degrees(actual) - value).abs() <= 0.5e-7);
    }
    assert_eq!(header.center.zoom, 2);
    let metadata: serde_json::Value =
        serde_json::from_str(&reader.metadata().expect("metadata")).expect("JSON");
    assert_eq!(metadata["elivagar"]["config"]["ocean"]["mode"], "none");
}

#[test]
#[allow(clippy::too_many_lines)]
fn ocean_artifact_assembly_has_world_bounds_and_no_run_provenance() {
    let dir = tempfile::Builder::new()
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("create tempdir");
    let key = crate::ocean::OceanArtifactKey {
        source: crate::ocean::OceanSourceKey {
            full_shp_xxh128: crate::ocean::Xxh128::from_u128(1),
            full_shx_xxh128: crate::ocean::Xxh128::from_u128(2),
            simplified_shp_xxh128: None,
            simplified_shx_xxh128: None,
            min_zoom: 0,
            max_zoom: 14,
            policy_version: crate::ocean::OCEAN_POLICY_VERSION,
        },
        compression_level: 6,
    };
    let output_path = dir.path().join("ocean.pmtiles");
    let tmp_dir = dir.path().join("scratch");
    // The artifact streams its tile blob through scratch, as ocean_build does.
    std::fs::create_dir_all(&tmp_dir).expect("scratch dir");
    // A key whose level or zoom range the artifact cannot honour is refused.
    let mut bad_level = key.clone();
    bad_level.compression_level = 11;
    assert!(AssembleSpec::ocean_artifact(bad_level, &output_path, &tmp_dir).is_err());
    let mut bad_zooms = key.clone();
    bad_zooms.source.max_zoom = 12;
    assert!(AssembleSpec::ocean_artifact(bad_zooms, &output_path, &tmp_dir).is_err());
    let mut sort_reader = one_tile_sort_reader(&dir.path().join("chunks"));
    phase_assemble_with_ocean(
        &mut sort_reader,
        AssembleSpec::ocean_artifact(key.clone(), &output_path, &tmp_dir).expect("artifact spec"),
        &test_resources(&TilegenConfig::for_test()),
    )
    .expect("artifact assembly opens no PBF");
    let reader = crate::archive::Archive::open(&output_path).expect("open");
    let header = reader.header();
    assert_eq!((header.min_zoom, header.max_zoom), (0, 14));
    assert_eq!(header.center.zoom, 2);
    assert_eq!(header.tile_type, crate::archive::TileType::Mvt);
    assert_eq!(header.tile_compression, crate::archive::Compression::Gzip);
    assert_eq!(
        header.bounds,
        crate::archive::E7Bbox {
            west: -1_800_000_000,
            south: -850_500_000,
            east: 1_800_000_000,
            north: 850_500_000,
        }
    );
    assert_eq!((header.center.lon, header.center.lat), (0, 0));
    let text = reader.metadata().expect("metadata");
    assert!(text.contains(&format!("\"ocean_artifact\":{}", key.json())));
    let metadata: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert!(metadata.get("elivagar").is_none());
    assert!(metadata.get("source_pbf").is_none());
    let layers = metadata["vector_layers"].as_array().expect("vector_layers");
    assert_eq!(
        layers.len(),
        1,
        "the artifact declares only the ocean layer"
    );
    assert_eq!(layers[0]["id"], "ocean");
    let keys: Vec<&String> = metadata.as_object().expect("object").keys().collect();
    assert!(
        !keys.iter().any(|k| k.contains("replication")),
        "no replication timestamp member: {keys:?}"
    );
}

#[test]
fn phase_assemble_propagates_source_pbf_filename_to_metadata() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let chunks_dir = dir.path().join("chunks");
    let output_path = dir.path().join("phase_assemble_meta.pmtiles");
    let tmp_dir = dir.path().join("tmp");
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
    let mut sort_reader = one_tile_sort_reader(&chunks_dir);

    let config = TilegenConfig {
        pbf_path: dir.path().join("source-file.osm.pbf"),
        output_path: output_path.clone(),
        tmp_dir,
        ..TilegenConfig::for_test()
    };

    write_assembly_pbf(&config.pbf_path);
    phase_assemble(&mut sort_reader, &config).expect("assemble should succeed");

    let reader = crate::archive::Archive::open(&output_path).expect("open generated pmtiles");
    let metadata = reader.metadata().expect("read metadata");
    let parsed: serde_json::Value = serde_json::from_str(&metadata).expect("parse metadata json");
    assert_eq!(parsed["source_pbf"], "source-file.osm.pbf");
    assert!(parsed.get("osmosis_replication_timestamp").is_none());
}

#[test]
fn phase_assemble_propagates_replication_timestamp_to_metadata() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let chunks_dir = dir.path().join("chunks");
    let output_path = dir.path().join("phase_assemble_meta_ts.pmtiles");
    let tmp_dir = dir.path().join("tmp");
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
    let mut sort_reader = one_tile_sort_reader(&chunks_dir);

    let pbf_path = dir.path().join("replication-source.osm.pbf");
    write_synthetic_pbf(
        &pbf_path,
        PbfCompression::default(),
        HeaderBuilder::new().replication_timestamp(1_700_000_123),
        [],
    );

    let config = TilegenConfig {
        pbf_path,
        output_path: output_path.clone(),
        tmp_dir,
        ..TilegenConfig::for_test()
    };

    phase_assemble(&mut sort_reader, &config).expect("assemble should succeed");

    let reader = crate::archive::Archive::open(&output_path).expect("open generated pmtiles");
    let metadata = reader.metadata().expect("read metadata");
    let parsed: serde_json::Value = serde_json::from_str(&metadata).expect("parse metadata json");
    assert_eq!(parsed["source_pbf"], "replication-source.osm.pbf");
    assert_eq!(parsed["osmosis_replication_timestamp"], 1_700_000_123);
}

#[test]
#[allow(clippy::too_many_lines)]
fn phase_assemble_tile_format_sets_consistent_payload_contract() {
    let dir = tempfile::tempdir().expect("create tempdir");

    // MVT contract: gzip-compressed MVT payload, explicit MVT tile type in header.
    let mvt_chunks_dir = dir.path().join("chunks_mvt");
    let mvt_output = dir.path().join("phase_assemble_contract_mvt.pmtiles");
    let mvt_tmp = dir.path().join("tmp_mvt");
    std::fs::create_dir_all(&mvt_tmp).expect("create mvt tmp dir");
    let mut mvt_sort_reader = one_tile_sort_reader(&mvt_chunks_dir);
    let mvt_config = TilegenConfig {
        pbf_path: dir.path().join("contract-mvt.osm.pbf"),
        output_path: mvt_output.clone(),
        tmp_dir: mvt_tmp,
        ..TilegenConfig::for_test()
    };
    write_assembly_pbf(&mvt_config.pbf_path);
    let _ = phase_assemble(&mut mvt_sort_reader, &mvt_config).expect("mvt assemble should succeed");
    let mvt_reader = crate::archive::Archive::open(&mvt_output).expect("open mvt pmtiles");
    let mvt_metadata = mvt_reader.metadata().expect("read mvt metadata");
    let mvt_json: serde_json::Value =
        serde_json::from_str(&mvt_metadata).expect("parse mvt metadata");
    assert_eq!(
        mvt_reader.header().tile_type,
        crate::archive::TileType::Mvt,
        "mvt header tile_type must be mvt"
    );
    assert_eq!(
        mvt_reader.header().tile_compression,
        crate::archive::Compression::Gzip,
        "mvt header tile_compression must be gzip"
    );
    assert_eq!(mvt_json["tile_payload_format"], "mvt");
    assert_eq!(mvt_json["tile_compression"], "gzip");

    // MLT contract: uncompressed payload, unknown tile type in PMTiles header + explicit metadata.
    // Gated with the encoder: without the mlt feature phase_assemble refuses
    // the format rather than writing tiles. The MVT half above is the part
    // that must hold in a default build.
    #[cfg(feature = "mlt")]
    {
        let mlt_chunks_dir = dir.path().join("chunks_mlt");
        let mlt_output = dir.path().join("phase_assemble_contract_mlt.pmtiles");
        let mlt_tmp = dir.path().join("tmp_mlt");
        std::fs::create_dir_all(&mlt_tmp).expect("create mlt tmp dir");
        let mut mlt_sort_reader = one_tile_sort_reader(&mlt_chunks_dir);
        let mlt_config = TilegenConfig {
            pbf_path: dir.path().join("contract-mlt.osm.pbf"),
            output_path: mlt_output.clone(),
            tmp_dir: mlt_tmp,
            tile_format: TilePayloadFormat::Mlt,
            ..TilegenConfig::for_test()
        };
        write_assembly_pbf(&mlt_config.pbf_path);
        let _ =
            phase_assemble(&mut mlt_sort_reader, &mlt_config).expect("mlt assemble should succeed");
        let mlt_reader = crate::archive::Archive::open(&mlt_output).expect("open mlt pmtiles");
        let mlt_metadata = mlt_reader.metadata().expect("read mlt metadata");
        let mlt_json: serde_json::Value =
            serde_json::from_str(&mlt_metadata).expect("parse mlt metadata");
        assert_eq!(
            mlt_reader.header().tile_type,
            crate::archive::TileType::Unknown,
            "mlt header tile_type should remain unknown"
        );
        assert_eq!(
            mlt_reader.header().tile_compression,
            crate::archive::Compression::None,
            "mlt header tile_compression should be none"
        );
        assert_eq!(mlt_json["tile_payload_format"], "mlt");
        assert_eq!(mlt_json["tile_compression"], "none");
    }
}
