use super::*;
use crate::test_support::test_resources;

#[test]
fn resources_resolve_defaults_and_refuse_budgets_below_minimum() {
    use crate::resources::{ByteBudget, Resources};
    let defaults = test_resources(&TilegenConfig::for_test());
    assert_eq!(defaults.sort_chunk, crate::resources::DEFAULT_SORT_BUDGET);
    assert_eq!(
        defaults.assemble_batch,
        crate::resources::DEFAULT_ASSEMBLE_BUDGET
    );
    assert_eq!(defaults.dedup_cap, crate::archive::DEFAULT_DEDUP_CAP);
    assert_eq!(
        defaults.way_admission(false).budget,
        crate::resources::DEFAULT_WAY_BUDGET
    );
    assert_eq!(
        defaults.way_admission(true).budget,
        crate::resources::DEFAULT_WAY_BUDGET_LOCATIONS
    );
    let explicit = TilegenConfig {
        way_inflight_budget: ByteBudget::new(crate::resources::MIN_BUDGET),
        ..TilegenConfig::for_test()
    };
    assert_eq!(
        test_resources(&explicit).way_admission(true).budget,
        crate::resources::MIN_BUDGET,
        "an explicit way budget outranks the mode default"
    );
    let tiny_sort = TilegenConfig {
        sort_chunk_size: ByteBudget::new(1),
        ..TilegenConfig::for_test()
    };
    assert!(Resources::resolve(&tiny_sort).is_err());
    let tiny_way = TilegenConfig {
        way_inflight_budget: ByteBudget::new(1),
        ..TilegenConfig::for_test()
    };
    assert!(Resources::resolve(&tiny_way).is_err());
    let tiny_assemble = TilegenConfig {
        assemble_batch_budget: ByteBudget::new(1),
        ..TilegenConfig::for_test()
    };
    assert!(Resources::resolve(&tiny_assemble).is_err());
}

#[test]
fn effective_tile_contract_matches_provenance_and_mlt_header() {
    let mut config = TilegenConfig::for_test();
    // Keep the established contract local: corpus/ is excluded from the
    // published crate, whose unit tests must still compile.
    let tile = RunPlan::resolve(&config)
        .expect("resolve plan")
        .contract
        .tile
        .provenance_json();
    assert_eq!(
        tile,
        serde_json::json!({
            "format": "mvt",
            "compression": "gzip",
            "base_compression_level": 6,
            "compression_policy": "zoom-v1",
        })
    );
    assert_eq!(compression_level_for_zoom(0, 6), 9);
    assert_eq!(compression_level_for_zoom(9, 6), 6);
    assert_eq!(compression_level_for_zoom(14, 6), 3);
    config.tile_format = TilePayloadFormat::Mlt;
    let contract = TileContract::from_fields(
        config.tile_format,
        config.tile_compression,
        config.compression_level,
    );
    assert_eq!(
        contract.provenance_json(),
        serde_json::json!({
            "format": "mlt", "compression": "none"
        })
    );
    assert_eq!(
        contract.writer().1.header_compression(),
        crate::archive::Compression::None
    );
    assert_eq!(contract.compression_counter(), 2);
    config.tile_compression = TileCompression::Brotli;
    // The nonexistent input proves validation occurs before input access.
    assert!(
        run(&config)
            .expect_err("Brotli is invalid for MLT")
            .to_string()
            .contains("brotli is MVT only")
    );
}

#[test]
fn library_entry_points_reject_invalid_compression_levels_before_io() {
    let mut config = TilegenConfig::for_test();
    for level in [10, 11, u32::MAX] {
        config.compression_level = level;
        let error =
            run(&config).expect_err("invalid compression level must fail before PBF access");
        assert!(error.to_string().contains("maximum supported level 9"));
        let error = ocean_build(
            &config.pbf_path,
            None,
            &config.output_path,
            &config.tmp_dir,
            level,
            config.threads,
        )
        .expect_err("invalid compression level must fail before shapefile access");
        assert!(error.to_string().contains("maximum supported level 9"));
    }
}

#[cfg(not(feature = "mlt"))]
#[test]
fn mlt_requires_build_support_before_input_or_scratch_access() {
    let config = TilegenConfig {
        tile_format: TilePayloadFormat::Mlt,
        tmp_dir: std::path::PathBuf::from("data/test-unsupported-mlt-scratch"),
        ..TilegenConfig::for_test()
    };
    assert!(!config.tmp_dir.exists());
    let error = run(&config).expect_err("MLT requires build support");
    assert!(error.to_string().contains("`mlt` feature"), "{error}");
    assert!(!config.tmp_dir.exists());
}
