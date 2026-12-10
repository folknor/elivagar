use super::*;
use crate::pipeline::{ErrorKind, TilegenConfig};
use crate::sort::{self, FeatureOrder};
use crate::test_support::{
    WayBlockShape, way_members_payload, write_injected_members_pbf, write_injected_way_pins_pbf,
    write_reshaped_way_block_pbf, write_synthetic_pbf, write_unindexed_synthetic_pbf,
};
use pbfhogg::block_builder::{BlockBuilder, HeaderBuilder};
use pbfhogg::writer::Compression as PbfCompression;
use std::path::Path;

/// Create and return `dir/name`, for helpers one test runs more than once.
fn fresh_subdir(dir: &Path, name: &str) -> std::path::PathBuf {
    let sub = dir.join(name);
    std::fs::create_dir(&sub).expect("create fixture subdirectory");
    sub
}

#[allow(clippy::unwrap_in_result)]
fn process_fixture(
    config: &TilegenConfig,
) -> Result<(sort::SortWriter<FeatureOrder>, MercBbox, Phase12Stats), PipelineError> {
    let plan = RunPlan::resolve(config).expect("resolve fixture plan");
    let input = PbfInput::open(&plan.pbf_path)?;
    phase_read_and_process(&plan, &plan.resources, &input)
}

/// Two closed squares of different sizes, ways 3 and 4, each the only outer
/// of its own forest multipolygon in its own relation block. The relation
/// blocks differ only in ids of equal varint length, so the relation stream
/// has two frames of equal decoded size, while the two relations emit
/// different records: replaying one twice and the other never changes the
/// output. Raw input carries the nodes in a node block and no blob index
/// metadata; locations input carries coordinates on the ways.
fn write_two_relation_frames_pbf(path: &std::path::Path, locations: bool) {
    let square = |way: i64| -> ([i64; 5], [(i32, i32); 5]) {
        let base = way * 10;
        #[allow(clippy::cast_possible_truncation)]
        let lon = 100_000_000 + (way as i32) * 10_000;
        #[allow(clippy::cast_possible_truncation)]
        let side = (way as i32) * 500;
        (
            [base, base + 1, base + 2, base + 3, base],
            [
                (590_000_000, lon),
                (590_000_000, lon + side),
                (590_000_000 + side, lon + side),
                (590_000_000 + side, lon),
                (590_000_000, lon),
            ],
        )
    };
    let mut nodes = BlockBuilder::new();
    let mut ways = BlockBuilder::new();
    for way in [3, 4] {
        let (refs, coords) = square(way);
        if locations {
            ways.add_way_with_locations(way, [], &refs, &coords, None);
        } else {
            for (node, (lat, lon)) in refs.iter().zip(coords).take(4) {
                nodes.add_node(*node, lat, lon, [], None);
            }
            ways.add_way(way, [], &refs, None);
        }
    }
    let relation = |id: i64, way: i64| {
        let mut block = BlockBuilder::new();
        block.add_relation(
            id,
            [("type", "multipolygon"), ("landuse", "forest")],
            &[pbfhogg::block_builder::MemberData {
                id: pbfhogg::MemberId::Way(way),
                role: "outer",
            }],
            None,
        );
        block
    };
    if locations {
        let header = HeaderBuilder::new().optional_feature("LocationsOnWays");
        let blocks = [ways, relation(100, 3), relation(101, 4)];
        write_synthetic_pbf(path, PbfCompression::None, header, blocks);
    } else {
        let blocks = [nodes, ways, relation(100, 3), relation(101, 4)];
        write_unindexed_synthetic_pbf(path, HeaderBuilder::new(), blocks);
    }
}

/// Run phase12 over the two-frame fixture with the relation buffer capped
/// at `cap` bytes (`None`: the default cap, which holds both frames).
fn relation_cap_fixture(dir: &Path, locations: bool, cap: Option<usize>) -> Phase12Stats {
    let config = TilegenConfig {
        pbf_path: dir.join("relations.osm.pbf"),
        tmp_dir: dir.join("tmp"),
        force_sorted: !locations,
        ..TilegenConfig::for_test()
    };
    write_two_relation_frames_pbf(&config.pbf_path, locations);
    let mut plan = RunPlan::resolve(&config).expect("resolve fixture plan");
    if let Some(cap) = cap {
        plan.resources.rel_blocks_buffer_cap = cap;
    }
    let input = PbfInput::open(&plan.pbf_path).expect("open fixture");
    phase_read_and_process(&plan, &plan.resources, &input)
        .map(|(_, _, stats)| stats)
        .expect("phase12 succeeds")
}

/// A spilled relation buffer replays the recorded frames on both input
/// shapes and loses nothing: neither the prefix it held and dropped when the
/// cap tripped (cap of one frame) nor anything when it never buffered (cap
/// zero).
fn assert_spilled_relations_replay(dir: &Path, locations: bool) {
    let held = relation_cap_fixture(&fresh_subdir(dir, "held"), locations, None);
    assert!(!held.relation_blocks_spilled);
    assert_eq!(held.relation_blocks_buffered, 2);
    assert_eq!(held.rel_count, 2);
    assert_eq!(held.missing_refs.missing_relation_way_refs, 0);
    assert!(held.sort_records > 0);
    // Both frames decode to the same size, so this cap holds the first and
    // trips on the second.
    assert_eq!(held.relation_blocks_bytes % 2, 0);
    let one_frame = held.relation_blocks_bytes / 2;
    for cap in [one_frame, 0] {
        let sub = fresh_subdir(dir, &format!("cap-{cap}"));
        let spilled = relation_cap_fixture(&sub, locations, Some(cap));
        assert!(spilled.relation_blocks_spilled, "cap {cap} must spill");
        assert_eq!(spilled.relation_blocks_buffered, 0);
        assert_eq!(spilled.rel_count, 2, "cap {cap}");
        assert_eq!(spilled.missing_refs.missing_relation_way_refs, 0);
        assert_eq!(spilled.sort_records, held.sort_records, "cap {cap}");
        assert_eq!(spilled.sort_record_bytes, held.sort_record_bytes);
    }
}

/// Forty one-node blocks, five times the ordered source's credit window at
/// one decode thread.
fn ordered_source_fixture(dir: &std::path::Path) -> PbfInput {
    let path = dir.join("many-blocks.osm.pbf");
    let blocks = (1..=40).map(|id| {
        let mut block = BlockBuilder::new();
        block.add_node(id, 550_000_000, 100_000_000, [], None);
        block
    });
    write_synthetic_pbf(&path, PbfCompression::None, HeaderBuilder::new(), blocks);
    PbfInput::open(&path).expect("open fixture")
}

fn first_node_id(block: &PrimitiveBlock) -> i64 {
    match block.elements().next() {
        Some(pbfhogg::Element::DenseNode(node)) => node.id(),
        Some(pbfhogg::Element::Node(node)) => node.id(),
        _ => panic!("expected a node block"),
    }
}

/// Three decoders over forty blobs make out-of-order completions likely;
/// the reorder is what this checks, though nothing forces one.
#[test]
fn the_ordered_source_delivers_file_order_with_ranges() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "the_ordered_source_delivers_file_order_with_ranges",
    );
    let input = ordered_source_fixture(&dir);
    let len = input.pin.metadata().expect("stat fixture").len();
    let mut source = BlockSource::spawn_ordered(&input, len, 3).expect("spawn source");
    let mut ids = Vec::new();
    let mut previous_end = None;
    while let Some(item) = source.recv() {
        let decoded = item.expect("decoded block");
        let range = decoded.range.expect("main pass records frame ranges");
        // Data frames follow the header frame back to back.
        if let Some(end) = previous_end {
            assert_eq!(range.start, end, "frames are adjacent in file order");
        }
        previous_end = Some(range.end);
        ids.push(first_node_id(&decoded.block));
    }
    source.finish();
    assert_eq!(ids, (1..=40).collect::<Vec<_>>());
    assert_eq!(previous_end, Some(len));
}

/// A smoke test: the sleep makes a parked reader likely, not certain.
#[test]
fn an_ordered_source_dropped_mid_stream_shuts_down() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "an_ordered_source_dropped_mid_stream_shuts_down",
    );
    let input = ordered_source_fixture(&dir);
    let len = input.pin.metadata().expect("stat fixture").len();
    let mut source = BlockSource::spawn_ordered(&input, len, 1).expect("spawn source");
    let first = source.recv().expect("a block").expect("decoded block");
    assert_eq!(first_node_id(&first.block), 1);
    // Let the reader fill the window and park on a credit, then drop the
    // source as an error return would: the drop must close the window and
    // join the reader rather than hang.
    std::thread::sleep(std::time::Duration::from_millis(50));
    drop(source);
}

#[test]
fn spilled_relations_replay_their_frames_on_locations_input() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "spilled_relations_replay_their_frames_on_locations_input",
    );
    assert_spilled_relations_replay(&dir, true);
}

#[test]
fn spilled_relations_replay_their_frames_on_raw_input() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "spilled_relations_replay_their_frames_on_raw_input",
    );
    assert_spilled_relations_replay(&dir, false);
}

/// Rewrite the element-kind byte of the blob index whose id range is
/// `min..=max` and kind `from`, in an uncompressed fixture. The index layout
/// is pbfhogg's v3 `BlobIndex` (version, kind ordinal, min id, max id, ...);
/// only tests forge it, to build input whose claims lie.
fn forge_index_kind(path: &std::path::Path, from: u8, to: u8, min: i64, max: i64) {
    let mut bytes = std::fs::read(path).expect("read fixture");
    // BlobHeader field 2 (indexdata), length 42, then the index itself, so
    // the match can only be a header's index, never body bytes.
    let mut needle = vec![0x12, 42, 0x03, from];
    needle.extend_from_slice(&min.to_le_bytes());
    needle.extend_from_slice(&max.to_le_bytes());
    let mut hits = bytes
        .windows(needle.len())
        .enumerate()
        .filter(|(_, window)| *window == needle.as_slice())
        .map(|(at, _)| at);
    let at = hits.next().expect("blob index present");
    assert!(hits.next().is_none(), "blob index ambiguous");
    bytes[at + 3] = to;
    std::fs::write(path, bytes).expect("write forged fixture");
}

/// Locations fixture with relation blob 100 claiming to hold ways, and
/// optionally the way blob claiming to hold relations.
#[allow(clippy::unwrap_in_result)]
fn forged_index_fixture(
    dir: &Path,
    relation_lies: bool,
    ways_lie: bool,
) -> Result<Phase12Stats, PipelineError> {
    const WAY: u8 = 1;
    const RELATION: u8 = 2;
    let config = TilegenConfig {
        pbf_path: dir.join("forged.osm.pbf"),
        tmp_dir: dir.join("tmp"),
        ..TilegenConfig::for_test()
    };
    write_two_relation_frames_pbf(&config.pbf_path, true);
    if relation_lies {
        forge_index_kind(&config.pbf_path, RELATION, WAY, 100, 100);
    }
    if ways_lie {
        forge_index_kind(&config.pbf_path, WAY, RELATION, 3, 4);
    }
    process_fixture(&config).map(|(_, _, stats)| stats)
}

/// The prepass trusts blob index claims and the main pass reads bodies, so a
/// relation blob indexed as ways would lose its boundary metadata silently;
/// the relation counts catch it, and a way blob indexed as relations (which
/// the prepass decodes and finds no relation in) cannot offset it.
#[test]
fn a_relation_blob_indexed_as_ways_refuses_the_input() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "a_relation_blob_indexed_as_ways_refuses_the_input",
    );
    for ways_lie in [false, true] {
        let sub = fresh_subdir(&dir, &format!("ways-lie-{ways_lie}"));
        let Err(err) = forged_index_fixture(&sub, true, ways_lie) else {
            panic!("forged index must refuse");
        };
        assert_eq!(err.kind(), ErrorKind::InputRefused, "{err}");
        assert!(err.to_string().contains("saw 1 relations"), "{err}");
    }
}

#[test]
fn a_way_blob_indexed_as_relations_is_harmless() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "a_way_blob_indexed_as_relations_is_harmless",
    );
    let stats = forged_index_fixture(&dir, false, true).expect("prepass finds no relation there");
    assert_eq!(stats.rel_count, 2);
}

#[test]
fn prepass_relation_count_check() {
    assert!(check_prepass_relations(Some(3), 3).is_ok());
    let fewer = check_prepass_relations(Some(2), 3).expect_err("missed relation");
    assert_eq!(fewer.kind(), ErrorKind::InputRefused);
    let more = check_prepass_relations(Some(4), 3).expect_err("impossible surplus");
    assert_eq!(more.kind(), ErrorKind::Internal);
    let none = check_prepass_relations(None, 0).expect_err("unjoined prepass");
    assert_eq!(none.kind(), ErrorKind::Internal);
}

#[allow(clippy::unwrap_in_result)]
fn injected_members_fixture(
    dir: &Path,
    payload: Option<&[u8]>,
) -> Result<Phase12Stats, PipelineError> {
    let config = TilegenConfig {
        pbf_path: dir.join("injected.osm.pbf"),
        tmp_dir: dir.join("tmp"),
        ..TilegenConfig::for_test()
    };
    write_injected_members_pbf(&config.pbf_path, payload);
    process_fixture(&config).map(|(_, _, stats)| stats)
}

#[allow(clippy::unwrap_in_result)]
fn block_kind_fixture(dir: &Path, shape: WayBlockShape) -> Result<Phase12Stats, PipelineError> {
    let config = TilegenConfig {
        pbf_path: dir.join("block-kinds.osm.pbf"),
        tmp_dir: dir.join("tmp"),
        force_sorted: true,
        ..TilegenConfig::for_test()
    };
    write_reshaped_way_block_pbf(&config.pbf_path, shape);
    process_fixture(&config).map(|(_, _, stats)| stats)
}

#[allow(clippy::unwrap_in_result)]
fn injected_pins_fixture(
    dir: &Path,
    pin_bitmap: Option<&[u8]>,
) -> Result<(sort::SortWriter<FeatureOrder>, Phase12Stats), PipelineError> {
    let config = TilegenConfig {
        pbf_path: dir.join("injected-pins.osm.pbf"),
        tmp_dir: dir.join("tmp"),
        ..TilegenConfig::for_test()
    };
    write_injected_way_pins_pbf(&config.pbf_path, pin_bitmap);
    process_fixture(&config).map(|(writer, _, stats)| (writer, stats))
}

#[test]
fn unsorted_nodes_under_force_sorted_refuse_the_input() {
    // The sorted node store used to assert on this, aborting the process;
    // it now fails the run as refused input, carried out of the node worker.
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "unsorted_nodes_under_force_sorted_refuse_the_input",
    );
    let pbf_path = dir.join("unsorted.osm.pbf");
    let mut builder = BlockBuilder::new();
    builder.add_node(10, 550_000_000, 100_000_000, [], None);
    builder.add_node(5, 550_000_100, 100_000_100, [], None);
    write_synthetic_pbf(
        &pbf_path,
        PbfCompression::None,
        HeaderBuilder::new(),
        [builder],
    );
    let config = TilegenConfig {
        pbf_path,
        tmp_dir: dir.join("tmp"),
        force_sorted: true,
        ..TilegenConfig::for_test()
    };
    let err = process_fixture(&config)
        .map(|_| ())
        .expect_err("non-increasing node IDs must fail the run");
    assert_eq!(err.kind(), ErrorKind::InputRefused);
    assert!(matches!(
        std::error::Error::source(&err)
            .and_then(|e| e.downcast_ref::<crate::node_index::NodeStoreError>()),
        Some(crate::node_index::NodeStoreError::NotIncreasing {
            node_id: 5,
            previous: 10
        })
    ));
}

#[test]
fn a_node_block_after_the_first_way_block_refuses_the_input() {
    // The raw path finalizes its node store at the first way block; a later
    // node block used to panic and now refuses the input.
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "a_node_block_after_the_first_way_block_refuses_the_input",
    );
    let pbf_path = dir.join("late-nodes.osm.pbf");
    let mut nodes = BlockBuilder::new();
    nodes.add_node(1, 550_000_000, 100_000_000, [], None);
    let mut ways = BlockBuilder::new();
    ways.add_way(10, [("highway", "residential")], &[1, 2], None);
    let mut late = BlockBuilder::new();
    late.add_node(2, 550_000_100, 100_000_100, [], None);
    write_synthetic_pbf(
        &pbf_path,
        PbfCompression::None,
        HeaderBuilder::new(),
        [nodes, ways, late],
    );
    let config = TilegenConfig {
        pbf_path,
        tmp_dir: dir.join("tmp"),
        force_sorted: true,
        ..TilegenConfig::for_test()
    };
    let err = process_fixture(&config)
        .map(|_| ())
        .expect_err("a late node block must fail the run");
    assert_eq!(err.kind(), ErrorKind::InputRefused);
}

#[test]
fn a_mixed_labelled_block_of_one_kind_is_routed_by_its_elements() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "a_mixed_labelled_block_of_one_kind_is_routed_by_its_elements",
    );
    // pbfhogg labels a block with a changeset group Mixed; its ways used to
    // be dropped without a trace.
    let stats = block_kind_fixture(&dir, WayBlockShape::ChangesetGroup)
        .expect("a ways-only block labelled Mixed is read");
    assert_eq!(stats.way_count, 1);
    assert_eq!(stats.rel_count, 1);
}

#[test]
fn a_ways_block_labelled_as_nodes_is_routed_by_its_kind_set() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "a_ways_block_labelled_as_nodes_is_routed_by_its_kind_set",
    );
    // An empty dense group in front of the ways makes the label read nodes;
    // the node worker used to refuse the way. The kind set holds ways alone.
    let stats = block_kind_fixture(&dir, WayBlockShape::EmptyDenseBeforeWays)
        .expect("a ways-only block labelled nodes is read");
    assert_eq!(stats.way_count, 1);
    assert_eq!(stats.rel_count, 1);
}

#[test]
fn a_block_of_several_kinds_refuses_the_input() {
    let dir = crate::SCRATCH.dir(module_path!(), "a_block_of_several_kinds_refuses_the_input");
    let err = block_kind_fixture(&dir, WayBlockShape::RelationGroup)
        .map(|_| ())
        .expect_err("ways and a relation in one block must fail the run");
    assert_eq!(err.kind(), ErrorKind::InputRefused);
}

#[test]
fn a_relation_hidden_behind_a_way_label_refuses_the_input() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "a_relation_hidden_behind_a_way_label_refuses_the_input",
    );
    // The group's first element names the label, so the block is labelled
    // ways; routing reads the exact kind set and refuses it at decode.
    let err = block_kind_fixture(&dir, WayBlockShape::RelationInWayGroup)
        .map(|_| ())
        .expect_err("a relation in a way group must fail the run");
    assert_eq!(err.kind(), ErrorKind::InputRefused);
}

#[test]
fn injected_members_end_to_end_marks_ways_with_block_local_pins() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "injected_members_end_to_end_marks_ways_with_block_local_pins",
    );
    let stats = injected_members_fixture(&dir, Some(&way_members_payload(3, &[0x04])))
        .expect("valid injected PBF should succeed");
    // The header declares WayMembers-v1 but NOT SharedNodePins-v1, so membership
    // is injected while pins fall back to the block-local path. This proves the
    // two injected sources compose independently: MemberSource::Injected riding
    // alongside PinSource::BlockLocal.
    assert_eq!(stats.relation_plan_needed_ways, 0);
    assert_eq!(stats.relation_plan_superset_ways, 0);
    // Exactly the one set bit (position 2) was consumed - no over-marking.
    assert_eq!(stats.way_members_marked, 1);
    // The relation resolved its member way in the way_index, proving the bit
    // marked way position 2 and not some neighbour: an off-by-one leaves way 3
    // out of the index and this counter fires.
    assert_eq!(stats.rel_count, 1);
    assert_eq!(stats.missing_refs.missing_relation_way_refs, 0);
}

#[test]
fn injected_members_missing_field5_fails_run() {
    let dir = crate::SCRATCH.dir(module_path!(), "injected_members_missing_field5_fails_run");
    // Header still declares WayMembers-v1 but no field 5 is present: absence is
    // corrupt enrichment.
    assert!(injected_members_fixture(&dir, None).is_err());
}

#[test]
fn injected_members_malformed_field5_fails_run() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "injected_members_malformed_field5_fails_run",
    );
    // Version byte 0x02 - pbfhogg's accessor yields None, same corrupt class,
    // proving the malformed arm flows through the decode worker and the `?`.
    assert!(injected_members_fixture(&dir, Some(&[2, 3, 4])).is_err());
}

#[test]
fn injected_members_count_mismatch_fails_run() {
    let dir = crate::SCRATCH.dir(module_path!(), "injected_members_count_mismatch_fails_run");
    // Encoded count 4 with a one-byte bitmap over 3 actual ways. 4.div_ceil(8)
    // == 1, so pbfhogg's internal length check passes; the failure comes from
    // elivagar's encoded-vs-actual compare - the within-one-byte producer bug.
    assert!(injected_members_fixture(&dir, Some(&way_members_payload(4, &[0x04]))).is_err());
}

/// Drain a sort reader and count its records and retained vertices.
fn sum_geometry_cmd_words(mut reader: sort::SortReader<FeatureOrder>) -> (u64, u64) {
    let mut records = 0u64;
    let mut words = 0u64;
    for partition in reader.take_partitions() {
        let mut reader = sort::SortPartitionReader::<FeatureOrder>::open(&partition)
            .expect("open sort partition");
        while let Some(rec) = reader.next().expect("read sort record") {
            records += 1;
            let record = crate::wire_format::FeatureRecord::read(&rec.data).expect("valid feature");
            words += record.geom.raw_points().len() as u64;
        }
    }
    (records, words)
}

#[test]
fn injected_pins_end_to_end_pins_vertex_through_dp() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "injected_pins_end_to_end_pins_vertex_through_dp",
    );
    // Pinned: field 20 = 0x02 pins ref position 1, the collinear middle vertex.
    let (pin_sw, pin_stats) = injected_pins_fixture(&fresh_subdir(&dir, "pinned"), Some(&[0x02]))
        .expect("pinned injected PBF should succeed");
    assert_eq!(
        pin_stats.way_pins_marked, 1,
        "one vertex pinned via field 20"
    );
    let (pin_records, pin_words) = sum_geometry_cmd_words(pin_sw.finish().expect("finish pinned"));

    // Unpinned: no field 20 -> all-false mask, DP free to drop the middle vertex.
    let (nopin_sw, nopin_stats) = injected_pins_fixture(&fresh_subdir(&dir, "unpinned"), None)
        .expect("unpinned injected PBF should succeed");
    assert_eq!(
        nopin_stats.way_pins_marked, 0,
        "no field 20 -> nothing pinned"
    );
    let (nopin_records, nopin_words) =
        sum_geometry_cmd_words(nopin_sw.finish().expect("finish unpinned"));

    assert!(
        pin_records > 0 && nopin_records > 0,
        "the motorway emits records at simplified zooms in both runs"
    );
    assert!(
        pin_words > nopin_words,
        "the pin retains the collinear middle vertex that DP otherwise drops: \
         pinned {pin_words} geometry words vs unpinned {nopin_words}"
    );
}

/// Layers of the records one raw-input way emits: nodes 1 to 5 trace a
/// square whose node 5 sits on node 1's location, and way 10 is a
/// pedestrian area=yes over `refs`.
fn area_yes_plaza_layers(dir: &Path, refs: &[i64]) -> Vec<crate::shortbread::Layer> {
    let pbf_path = dir.join("plaza.osm.pbf");
    let mut nodes = BlockBuilder::new();
    let corners = [
        (550_000_000, 100_000_000),
        (550_000_000, 100_010_000),
        (550_010_000, 100_010_000),
        (550_010_000, 100_000_000),
        (550_000_000, 100_000_000),
    ];
    for (id, (lat, lon)) in (1..).zip(corners) {
        nodes.add_node(id, lat, lon, [], None);
    }
    let mut ways = BlockBuilder::new();
    ways.add_way(10, [("highway", "pedestrian"), ("area", "yes")], refs, None);
    write_synthetic_pbf(
        &pbf_path,
        PbfCompression::None,
        HeaderBuilder::new(),
        [nodes, ways],
    );
    let config = TilegenConfig {
        pbf_path,
        tmp_dir: dir.join("tmp"),
        force_sorted: true,
        ..TilegenConfig::for_test()
    };
    let (writer, _, _) = process_fixture(&config).expect("plaza fixture runs");
    let mut reader = writer.finish().expect("finish plaza sort");
    let mut layers = Vec::new();
    for partition in reader.take_partitions() {
        let mut reader = sort::SortPartitionReader::<FeatureOrder>::open(&partition)
            .expect("open sort partition");
        while let Some(rec) = reader.next().expect("read sort record") {
            layers.push(rec.key.layer().expect("profile layer"));
        }
    }
    layers
}

#[test]
fn closure_is_node_identity_not_coinciding_coordinates() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "closure_is_node_identity_not_coinciding_coordinates",
    );
    use crate::shortbread::Layer;
    // Endpoints are one node: a ring, and area=yes keeps only the area.
    let ring = area_yes_plaza_layers(&fresh_subdir(&dir, "ring"), &[1, 2, 3, 4, 1]);
    assert!(ring.contains(&Layer::StreetPolygons), "{ring:?}");
    assert!(!ring.contains(&Layer::Streets), "{ring:?}");
    // Distinct endpoint nodes at one location: an open way, so no fill and
    // the area tag does not remove its line.
    let open = area_yes_plaza_layers(&fresh_subdir(&dir, "open"), &[1, 2, 3, 4, 5]);
    assert!(open.contains(&Layer::Streets), "{open:?}");
    assert!(!open.contains(&Layer::StreetPolygons), "{open:?}");
}

#[test]
fn area_yes_drops_the_line_of_a_closed_way_too_short_to_be_a_ring() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "area_yes_drops_the_line_of_a_closed_way_too_short_to_be_a_ring",
    );
    // Endpoints are one node but fewer than four points remain: no fill, and
    // area=yes still forbids the line, as Planetiler's `canBeLine` does. Node
    // 99 does not exist, so the last case is a ring shortened by a missing ref.
    for (case, refs) in [&[1, 2, 1][..], &[1, 2, 99, 1]].into_iter().enumerate() {
        let layers = area_yes_plaza_layers(&fresh_subdir(&dir, &format!("case-{case}")), refs);
        assert!(layers.is_empty(), "{refs:?}: {layers:?}");
    }
}

#[test]
fn injected_pins_wrong_length_bitmap_fails_run() {
    let dir = crate::SCRATCH.dir(
        module_path!(),
        "injected_pins_wrong_length_bitmap_fails_run",
    );
    // A 3-ref way needs ceil(3/8) = 1 bitmap byte; a 2-byte field 20 is corrupt
    // enrichment, caught in the decode worker as a PipelineError (mirrors the
    // field-5 count-mismatch test - is_err, not should_panic).
    assert!(injected_pins_fixture(&dir, Some(&[0x02, 0x00])).is_err());
}
