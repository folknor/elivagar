use super::*;
use crate::shortbread::Layer;
use crate::{TileCompression, TilegenConfig};

/// A synthetic ocean source key, built by hand rather than by capturing real
/// shapefiles off disk.
fn test_source_key(simplified: bool) -> crate::ocean::OceanSourceKey {
    crate::ocean::OceanSourceKey {
        full_shp_xxh128: crate::ocean::Xxh128::from_u128(0xdead_beef),
        full_shx_xxh128: crate::ocean::Xxh128::from_u128(0xfeed_face),
        simplified_shp_xxh128: simplified.then(|| crate::ocean::Xxh128::from_u128(7)),
        simplified_shx_xxh128: simplified.then(|| crate::ocean::Xxh128::from_u128(8)),
        min_zoom: 0,
        max_zoom: 14,
        policy_version: crate::ocean::OCEAN_POLICY_VERSION,
    }
}

const TEST_INPUT: &str = "58c47f32d3a55b04a56813565efc78ac";

fn test_pbf_checkpoint(compression: ChunkCompression) -> PbfCheckpoint {
    PbfCheckpoint::new(
        &MercBbox {
            min_x: 0.1,
            min_y: 0.2,
            max_x: 0.8,
            max_y: 0.9,
        },
        42,
        TEST_INPUT.parse().expect("valid XXH3-128"),
        crate::provenance::producer_config(&TilegenConfig::for_test()),
        compression,
        crate::provenance::Effective {
            coordinate_source: crate::provenance::CoordinateSource::NodeStore,
            way_members: crate::provenance::MembershipSource::RelationScan,
            shared_node_pins: crate::provenance::PinScope::BlockLocal,
        },
    )
}

fn test_run_identity(ocean: OceanChunks) -> RunIdentity {
    RunIdentity {
        input_xxh3_128: TEST_INPUT.parse().expect("valid XXH3-128"),
        producer_config: crate::provenance::producer_config(&TilegenConfig::for_test()),
        sort_chunk_compression: ChunkCompression::None,
        ocean,
    }
}

fn computed_chunks() -> OceanChunks {
    OceanChunks::Computed {
        source_key: test_source_key(true),
    }
}

#[test]
fn pbf_checkpoint_roundtrips_every_field() {
    for (case, compression) in [
        ChunkCompression::None,
        ChunkCompression::Lz4,
        ChunkCompression::Snappy,
    ]
    .into_iter()
    .enumerate()
    {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            &format!("pbf_checkpoint_roundtrips_every_field_{case}"),
        );
        let saved = test_pbf_checkpoint(compression);
        saved.save(&dir).expect("save checkpoint");
        let loaded = PbfCheckpoint::load(&dir).expect("load checkpoint");
        assert_eq!(loaded, saved);
        let bounds = loaded.bounds();
        assert!((bounds.min_x - 0.1).abs() < 1e-10 && (bounds.max_y - 0.9).abs() < 1e-10);
    }
}

#[test]
fn chunk_completion_roundtrips_every_ocean_identity() {
    for (case, ocean) in [
        OceanChunks::None,
        computed_chunks(),
        OceanChunks::Band {
            source_key: test_source_key(false),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            &format!("chunk_completion_roundtrips_every_ocean_identity_{case}"),
        );
        let saved = ChunkCompletion::new(17, ocean, FillSpansRecord::none());
        saved.save(&dir).expect("save completion");
        assert_eq!(ChunkCompletion::load(&dir).expect("load completion"), saved);
    }
}

/// A computed and a band chunk set from the same source differ: the band
/// run left the interior to the artifact.
#[test]
fn band_and_computed_chunks_from_one_source_differ() {
    assert_ne!(
        computed_chunks(),
        OceanChunks::Band {
            source_key: test_source_key(true),
        }
    );
}

#[test]
fn missing_checkpoint_refuses_resume() {
    let dir = crate::SCRATCH.dir(module_path!(), "missing_checkpoint_refuses_resume");
    let error = PbfCheckpoint::load(&dir).expect_err("no checkpoint");
    assert_eq!(
        error.resume_refusal(),
        Some(&crate::ResumeRefusal::MissingCheckpoint)
    );
    assert_eq!(error.kind().exit_code(), 3);
}

/// A checkpoint path that cannot be read for a reason other than absence is
/// not a resume refusal: nothing shows the record is missing.
#[test]
fn unreadable_checkpoint_is_not_a_missing_one() {
    let dir = crate::SCRATCH.dir(module_path!(), "unreadable_checkpoint_is_not_a_missing_one");
    // A directory in the record's place makes the read fail with an OS
    // error other than NotFound.
    std::fs::create_dir(dir.join("checkpoint.txt")).expect("mkdir");
    let error = PbfCheckpoint::load(&dir).expect_err("unreadable");
    assert_eq!(error.resume_refusal(), None, "{error}");
    assert_eq!(error.kind(), crate::ErrorKind::Io, "{error}");
}

/// A record whose bytes are not UTF-8 is malformed, not unreadable.
#[test]
fn non_utf8_checkpoint_is_malformed() {
    let dir = crate::SCRATCH.dir(module_path!(), "non_utf8_checkpoint_is_malformed");
    std::fs::write(dir.join("checkpoint.txt"), [0xff, 0xfe, b'{']).expect("write");
    let error = PbfCheckpoint::load(&dir).expect_err("malformed");
    assert_eq!(
        error.resume_refusal(),
        Some(&crate::ResumeRefusal::MalformedCheckpoint)
    );
}

/// A v10 checkpoint, which still carried the ocean identity, is refused.
#[test]
fn earlier_checkpoint_version_is_refused() {
    let dir = crate::SCRATCH.dir(module_path!(), "earlier_checkpoint_version_is_refused");
    let mut doc = serde_json::to_value(test_pbf_checkpoint(ChunkCompression::None))
        .expect("serialize checkpoint");
    doc["version"] = serde_json::json!(10);
    doc["ocean"] = serde_json::json!({"mode": "none"});
    std::fs::write(dir.join("checkpoint.txt"), doc.to_string()).expect("write");
    let error = PbfCheckpoint::load(&dir).expect_err("v10 must be refused");
    assert!(error.to_string().contains("predates"), "{error}");
}

/// `--skip-to ocean` rebuilds the ocean, so it needs no completion record
/// and admits a different ocean input than the one that built the chunks.
#[test]
fn ocean_resume_admits_a_changed_ocean() {
    let dir = crate::SCRATCH.dir(module_path!(), "ocean_resume_admits_a_changed_ocean");
    test_pbf_checkpoint(ChunkCompression::None)
        .save(&dir)
        .expect("save");
    ChunkCompletion::new(50, computed_chunks(), FillSpansRecord::none())
        .save(&dir)
        .expect("save");
    let resume = admit(&dir, SkipTo::Ocean, &test_run_identity(OceanChunks::None))
        .expect("an ocean resume may change the ocean");
    assert_eq!(resume.pbf.chunks, 42);
    assert!(resume.completion.is_none());
}

#[test]
fn sort_resume_refuses_a_changed_ocean() {
    let dir = crate::SCRATCH.dir(module_path!(), "sort_resume_refuses_a_changed_ocean");
    test_pbf_checkpoint(ChunkCompression::None)
        .save(&dir)
        .expect("save");
    ChunkCompletion::new(50, computed_chunks(), FillSpansRecord::none())
        .save(&dir)
        .expect("save");
    for skip in [SkipTo::Sort, SkipTo::Assemble] {
        let Err(error) = admit(
            &dir,
            skip,
            &test_run_identity(OceanChunks::Band {
                source_key: test_source_key(true),
            }),
        ) else {
            panic!("{skip:?} must refuse ocean chunks from another producer");
        };
        assert!(
            error.to_string().contains("different ocean input"),
            "{error}"
        );
        assert_eq!(
            error.resume_refusal(),
            Some(&crate::ResumeRefusal::OceanChanged)
        );
    }
    let resume = admit(&dir, SkipTo::Sort, &test_run_identity(computed_chunks()))
        .expect("matching ocean admits");
    assert_eq!(resume.completion.map(|c| c.chunks), Some(50));
}

#[test]
fn resume_refuses_changed_input_producer_or_codec() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "resume_refuses_changed_input_producer_or_codec",
    );
    test_pbf_checkpoint(ChunkCompression::None)
        .save(&dir)
        .expect("save");
    let mut other_input = test_run_identity(OceanChunks::None);
    other_input.input_xxh3_128 = "aa5bb8650000000000000000deadbeef".parse().expect("hash");
    let mut other_producer = test_run_identity(OceanChunks::None);
    other_producer.producer_config = crate::provenance::producer_config(&TilegenConfig {
        max_zoom: 12,
        ..TilegenConfig::for_test()
    });
    let mut other_codec = test_run_identity(OceanChunks::None);
    other_codec.sort_chunk_compression = ChunkCompression::Lz4;
    for (run, expected) in [
        (other_input, "different PBF"),
        (other_producer, "max_zoom"),
        (other_codec, "compression"),
    ] {
        let Err(error) = admit(&dir, SkipTo::Ocean, &run) else {
            panic!("resume must refuse: {expected}");
        };
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(error.kind(), crate::ErrorKind::ResumeRefused);
        match (expected, error.resume_refusal()) {
            ("different PBF", Some(crate::ResumeRefusal::InputChanged))
            | ("compression", Some(crate::ResumeRefusal::SortCompressionChanged)) => {}
            ("max_zoom", Some(crate::ResumeRefusal::ProducerConfigChanged { fields })) => {
                assert!(fields.iter().any(|f| f.contains("max_zoom")), "{fields:?}");
            }
            (_, reason) => panic!("{expected}: unexpected reason {reason:?}"),
        }
    }
}

#[test]
fn missing_or_malformed_completion_refuses_sort_resume() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "missing_or_malformed_completion_refuses_sort_resume",
    );
    test_pbf_checkpoint(ChunkCompression::None)
        .save(&dir)
        .expect("save");
    let run = test_run_identity(OceanChunks::None);
    let Err(error) = admit(&dir, SkipTo::Assemble, &run) else {
        panic!("a missing completion record must refuse");
    };
    assert!(
        error.to_string().contains("may not have completed"),
        "{error}"
    );
    assert_eq!(
        error.resume_refusal(),
        Some(&crate::ResumeRefusal::MissingCompletion)
    );
    std::fs::write(dir.join("chunks_complete.json"), "17").expect("write");
    let Err(error) = admit(&dir, SkipTo::Sort, &run) else {
        panic!("a malformed completion record must refuse");
    };
    assert!(error.to_string().contains("is invalid"), "{error}");
    assert_eq!(
        error.resume_refusal(),
        Some(&crate::ResumeRefusal::MalformedCompletion)
    );
}

#[test]
fn clearing_the_completion_record_refuses_later_sort_resumes() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "clearing_the_completion_record_refuses_later_sort_resumes",
    );
    ChunkCompletion::new(17, OceanChunks::None, FillSpansRecord::none())
        .save(&dir)
        .expect("save");
    ChunkCompletion::clear(&dir).expect("clear");
    assert!(ChunkCompletion::load(&dir).is_err());
    ChunkCompletion::clear(&dir).expect("clearing an absent record is fine");
}

/// The completion record names its fill span file by count and digest, so a
/// resume reads back exactly the spans the ocean phase saved, and refuses a
/// missing or altered file rather than serve the wrong fills.
#[test]
fn fill_span_file_round_trips_and_refuses_a_missing_or_altered_file() {
    use crate::ocean::fills::{FillRange, FillSpans};
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "fill_span_file_round_trips_and_refuses_a_missing_or_altered_file",
    );
    let mut ranges = Vec::new();
    crate::ocean::fills::push_subtree_ranges(&mut ranges, 9, 300, 170, 9, 12);
    crate::ocean::fills::push_subtree_ranges(&mut ranges, 10, 600, 340, 10, 11);
    let fills = FillSpans::from_ranges(ranges);
    assert!(!fills.is_empty());
    let record = FillSpansRecord::save(&dir, &fills).expect("save spans");
    assert_eq!(record.load(&dir).expect("load spans"), fills);

    std::fs::write(
        dir.join(FILL_SPANS_FILE),
        FillSpans::from_ranges(Vec::<FillRange>::new()).to_bytes(),
    )
    .expect("overwrite spans");
    let error = record.load(&dir).expect_err("altered file refused");
    assert_eq!(
        error.resume_refusal(),
        Some(&crate::ResumeRefusal::MalformedCompletion)
    );
    std::fs::remove_file(dir.join(FILL_SPANS_FILE)).expect("remove spans");
    assert!(record.load(&dir).is_err(), "missing file refused");
}

/// The chunks encode the producer config, so a resume must reject a changed
/// one rather than reinterpret them and record settings the tiles were never
/// built under.
#[test]
fn producer_config_diff_names_the_changed_field() {
    let chunks = serde_json::json!({"min_zoom": 0, "max_zoom": 14, "polygon_simplify_factor": 1.0});
    let current =
        serde_json::json!({"min_zoom": 0, "max_zoom": 12, "polygon_simplify_factor": 1.0});
    let diffs = crate::provenance::producer_config_diff(&chunks, &current);
    assert_eq!(diffs.len(), 1, "only max_zoom changed: {diffs:?}");
    assert!(diffs[0].starts_with("max_zoom"), "{diffs:?}");
    assert!(diffs[0].contains("14"), "must report the checkpoint value");
    assert!(diffs[0].contains("12"), "must report this run's value");
    assert!(
        crate::provenance::producer_config_diff(&chunks, &chunks).is_empty(),
        "an unchanged config must not report a diff"
    );
}

/// Assemble-side settings are applied after the chunks are read, so changing
/// them on a resume is safe and must not be rejected.
#[test]
fn producer_config_excludes_assemble_side_settings() {
    let base = TilegenConfig {
        tile_compression: TileCompression::Gzip,
        compression_level: 6,
        ..TilegenConfig::for_test()
    };
    let recompressed = TilegenConfig {
        tile_compression: TileCompression::Brotli,
        compression_level: 9,
        ..TilegenConfig::for_test()
    };
    assert_eq!(
        crate::provenance::producer_config(&base),
        crate::provenance::producer_config(&recompressed),
        "tile compression and level are applied at assemble, not baked into chunks"
    );
}

/// Zoom range, fanout caps and simplification all decide what lands in the
/// chunks, so each must be visible to the resume guard.
#[test]
fn producer_config_covers_chunk_affecting_settings() {
    let base = TilegenConfig::for_test();
    let mut narrower = TilegenConfig::for_test();
    narrower.max_zoom = 12;
    assert_ne!(
        crate::provenance::producer_config(&base),
        crate::provenance::producer_config(&narrower)
    );

    let mut simplified = TilegenConfig::for_test();
    simplified.polygon_simplify_factor = crate::SimplifyFactor::new(2.0).expect("valid factor");
    assert_ne!(
        crate::provenance::producer_config(&base),
        crate::provenance::producer_config(&simplified)
    );

    let mut capped = TilegenConfig::for_test();
    capped
        .fanout_caps
        .set(Layer::Buildings, 2048)
        .expect("supported layer");
    assert_ne!(
        crate::provenance::producer_config(&base),
        crate::provenance::producer_config(&capped)
    );
}
