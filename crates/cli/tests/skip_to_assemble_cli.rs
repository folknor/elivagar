#![allow(clippy::unwrap_used)]

use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;

use pbfhogg::MemberId;
use pbfhogg::block_builder::{self, BlockBuilder, MemberData, Metadata};
use pbfhogg::writer::{Compression as PbfCompression, PbfWriter};

brokkr_test_scratch::declare!(SCRATCH, root = "../..");

/// A current-format checkpoint that a default-flag `--skip-to assemble` run will accept.
///
/// The producer config must equal what the CLI resolves, so it is built from
/// a `TilegenConfig` carrying the documented CLI defaults - zooms 0-14,
/// uncompressed sort chunks, no fanout caps,
/// `--polygon-simplify-factor 1.0` - and run through the same
/// `producer_config` the pipeline uses, rather than hand-encoded JSON that
/// would drift out of agreement silently.
///
/// The version and chunk codec are stated explicitly. Bumping CHECKPOINT_VERSION
/// without updating it fails this test loudly, which is the intent: the
/// version is what a resume checks first, so a test asserting resume
/// behaviour must state which format it is asserting about.
fn checkpoint_json(pbf_hash: &str) -> serde_json::Value {
    let config = elivagar::TilegenConfig {
        pbf_path: std::path::PathBuf::from("unused.osm.pbf"),
        output_path: std::path::PathBuf::from("unused.pmtiles"),
        tmp_dir: std::path::PathBuf::from("unused"),
        profile: elivagar::shortbread::Profile::Shortbread1_0,
        min_zoom: 0,
        max_zoom: 14,
        ocean: None,
        skip_to: None,
        in_memory: false,
        compression_level: 6,
        force_sorted: false,
        allow_unsafe_flat_index: false,
        threads: std::num::NonZeroUsize::MIN,
        way_inflight_budget: None,
        dedup_cap: None,
        sort_chunk_size: None,
        locations_on_ways: false,
        tile_format: elivagar::TilePayloadFormat::Mvt,
        tile_compression: elivagar::TileCompression::Gzip,
        compress_sort_chunks: elivagar::sort::ChunkCompression::None,
        fanout_caps: elivagar::FanoutCaps::default(),
        polygon_simplify_factor: elivagar::SimplifyFactor::default(),
    };
    serde_json::json!({
        "version": 28,
        "bounds": [0.0, 0.0, 1.0, 1.0],
        "chunks": 1,
        "input_xxh3_128": pbf_hash,
        "producer_config": elivagar::provenance::producer_config(&config),
        "sort_chunk_compression": "none",
        "effective": {
            "coordinate_source": "node_store",
            "way_members": "relation_scan",
            "shared_node_pins": "block_local",
        },
    })
}

/// A completion record saying the ocean phase finished with `chunks` chunks
/// and no ocean, matching a run that names no `--ocean`. The fill span
/// record is never read here: chunk-state validation refuses first.
fn completion_json(chunks: usize) -> String {
    serde_json::json!({
        "version": 28,
        "chunks": chunks,
        "ocean": {"mode": "none"},
        "fill_spans": {"spans": 0, "xxh3_128": "00000000000000000000000000000000"},
    })
    .to_string()
}

fn write_tiny_pbf(path: &Path) {
    let file = std::fs::File::create(path).expect("create pbf");
    let mut writer = PbfWriter::new(file, PbfCompression::default());
    let header = block_builder::HeaderBuilder::new()
        .sorted()
        .bbox(10.0, 59.0, 10.1, 59.1)
        .build()
        .expect("build pbf header");
    writer.write_header(&header).expect("write pbf header");

    let mut bb = BlockBuilder::new();
    let meta = Metadata {
        version: 1,
        timestamp: 1_700_000_123,
        changeset: 7,
        uid: 1,
        user: "test",
        visible: true,
    };
    // A simple POI-like node to guarantee at least one emitted feature/tile.
    bb.add_node(
        1,
        590_500_000,
        100_500_000,
        [("amenity", "cafe"), ("name", "Test Cafe")],
        Some(&meta),
    );
    if let Some(bytes) = bb.take().expect("take block") {
        writer
            .write_primitive_block(bytes)
            .expect("write data block");
    }
    writer.flush().expect("flush pbf");
}

fn write_missing_ref_pbf(path: &Path) {
    let file = std::fs::File::create(path).expect("create pbf");
    let mut writer = PbfWriter::new(file, PbfCompression::default());
    let header = block_builder::HeaderBuilder::new()
        .sorted()
        .bbox(10.0, 59.0, 10.1, 59.1)
        .build()
        .expect("build pbf header");
    writer.write_header(&header).expect("write pbf header");

    let meta = Metadata {
        version: 1,
        timestamp: 1_700_000_123,
        changeset: 7,
        uid: 1,
        user: "test",
        visible: true,
    };

    // Block 1: one valid node (also guarantees at least one emitted feature).
    let mut bb = BlockBuilder::new();
    bb.add_node(
        1,
        590_500_000,
        100_500_000,
        [("amenity", "cafe"), ("name", "Test Cafe")],
        Some(&meta),
    );
    if let Some(bytes) = bb.take().expect("take node block") {
        writer
            .write_primitive_block(bytes)
            .expect("write node block");
    }

    // Block 2: way with one missing node reference.
    bb.add_way(
        10,
        [("highway", "residential"), ("name", "Broken Way")],
        &[1, 999],
        Some(&meta),
    );
    if let Some(bytes) = bb.take().expect("take way block") {
        writer
            .write_primitive_block(bytes)
            .expect("write way block");
    }

    // Block 3: multipolygon relation with missing way ref + non-way + nested members.
    let members = [
        MemberData {
            id: MemberId::Way(555),
            role: "outer",
        },
        MemberData {
            id: MemberId::Node(1),
            role: "label",
        },
        MemberData {
            id: MemberId::Relation(777),
            role: "sub",
        },
    ];
    bb.add_relation(
        20,
        [
            ("type", "multipolygon"),
            ("building", "yes"),
            ("name", "Broken Relation"),
        ],
        &members,
        Some(&meta),
    );
    if let Some(bytes) = bb.take().expect("take relation block") {
        writer
            .write_primitive_block(bytes)
            .expect("write relation block");
    }

    writer.flush().expect("flush pbf");
}

fn run_elivagar(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_elivagar"))
        .args(args)
        .output()
        .expect("run elivagar")
}

fn run_elivagar_with_fifo(args: &[&str], fifo_path: &Path) -> (std::process::Output, String) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    make_fifo(fifo_path);

    // Drain the FIFO on a background thread while the child runs, exactly as
    // brokkr's real sidecar does. Reading only after the child exits would
    // silently lose markers once cumulative output exceeds the ~64 KiB pipe
    // buffer: the child writes O_NONBLOCK and discards on EAGAIN, so an
    // undrained pipe drops data instead of blocking. A bare run is well under
    // the buffer, but ELIVAGAR_LAYER_STATS or a larger fixture pushes counter
    // volume past it, so draining concurrently (not after exit) is the robust
    // pattern - and it mirrors what brokkr's real sidecar does.
    let mut reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo_path)
        .expect("open fifo reader");
    // Hold a writer open ourselves for the lifetime of the run. Without a live
    // writer, a non-blocking read on an empty FIFO returns Ok(0) (EOF), which
    // the drain loop would hit in the window before the child opens its own
    // write end and exit immediately. With this writer present that window
    // reads as WouldBlock instead, so the loop keeps polling until the child
    // has produced its output.
    let keepalive = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo_path)
        .expect("open fifo keepalive writer");

    let stop = Arc::new(AtomicBool::new(false));
    let drain_stop = Arc::clone(&stop);
    let drainer = std::thread::spawn(move || {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break, // all writers closed
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // Only stop on an empty pipe: any pending bytes are read
                    // (Ok(n)) before a WouldBlock is ever observed, so setting
                    // `stop` after the child exits cannot truncate its output.
                    if drain_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => panic!("fifo read: {e}"),
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let output = Command::new(env!("CARGO_BIN_EXE_elivagar"))
        .args(args)
        .env("BROKKR_MARKER_FIFO", fifo_path)
        .output()
        .expect("run elivagar");

    stop.store(true, Ordering::Relaxed);
    let fifo = drainer.join().expect("drain thread panicked");
    drop(keepalive);
    (output, fifo)
}

fn geographic_header(path: &Path) -> (elivagar::archive::E7Bbox, elivagar::archive::E7Center) {
    let archive = elivagar::archive::Archive::open(path).expect("open archive");
    (archive.header().bounds, archive.header().center)
}

fn make_fifo(path: &Path) {
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("fifo path");
    // SAFETY: mkfifo reads the nul-terminated path and does not retain it.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

fn counter_value(fifo: &str, key: &str) -> Option<String> {
    let prefix = format!("@{key}=");
    for line in fifo.lines() {
        for field in line.split_whitespace().skip(1) {
            if let Some(rest) = field.strip_prefix(&prefix) {
                return Some(rest.to_string());
            }
        }
    }
    None
}

#[test]
#[allow(clippy::too_many_lines)] // one checkpoint, every resume of it
fn skip_to_assemble_reuses_chunks_and_omits_phase3_metrics() {
    let dir = SCRATCH.dir(
        module_path!(),
        "skip_to_assemble_reuses_chunks_and_omits_phase3_metrics",
    );
    let pbf_path = dir.join("input.osm.pbf");
    let output_path = dir.join("out.pmtiles");
    let tmp_dir = dir.join("tmp");
    write_tiny_pbf(&pbf_path);

    let pbf_s = pbf_path.to_string_lossy().into_owned();
    let out_s = output_path.to_string_lossy().into_owned();
    let tmp_s = tmp_dir.to_string_lossy().into_owned();

    let first_fifo_path = dir.join("first.fifo");
    let (first, first_fifo) = run_elivagar_with_fifo(
        &[
            "run",
            &pbf_s,
            "--profile",
            "shortbread-1.0",
            "--output",
            &out_s,
            "--tmp-dir",
            &tmp_s,
            "--threads",
            "1",
        ],
        &first_fifo_path,
    );
    assert!(
        first.status.success(),
        "first run failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_header = geographic_header(&output_path);
    let (west, east) = (first_header.0.west, first_header.0.east);
    assert!(
        west > -1_800_000_000 && east < 1_800_000_000,
        "a single-node extract must not have world bounds"
    );
    let first_err = String::from_utf8_lossy(&first.stderr);
    assert!(!first_err.contains("phase3_ms="));
    assert!(!first_err.contains("tile_bytes_total="));
    assert!(!first_err.contains("tile_max_bytes="));
    assert!(!first_err.contains("oversize_top_1="));
    assert!(counter_value(&first_fifo, "phase3_ms").is_some());
    assert!(counter_value(&first_fifo, "tile_bytes_total").is_some());
    assert!(counter_value(&first_fifo, "tile_max_bytes").is_some());
    assert!(counter_value(&first_fifo, "oversize_top_1_bytes").is_some());

    let second_fifo_path = dir.join("second.fifo");
    let (second, second_fifo) = run_elivagar_with_fifo(
        &[
            "run",
            &pbf_s,
            "--profile",
            "shortbread-1.0",
            "--output",
            &out_s,
            "--tmp-dir",
            &tmp_s,
            "--threads",
            "1",
            "--skip-to",
            "assemble",
        ],
        &second_fifo_path,
    );
    assert!(
        second.status.success(),
        "skip-to assemble failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        geographic_header(&output_path),
        first_header,
        "assembly resume must inherit bounds and center"
    );
    let second_err = String::from_utf8_lossy(&second.stderr);
    assert!(second_err.contains("--- Skipping to assemble (using existing chunks) ---"));
    assert!(!second_err.contains("phase3_ms="));
    assert!(!second_err.contains("tile_bytes_total="));
    assert!(!second_err.contains("tile_max_bytes="));
    assert!(!second_err.contains("oversize_top_1="));
    assert!(counter_value(&second_fifo, "phase3_ms").is_none());
    assert!(counter_value(&second_fifo, "tile_bytes_total").is_some());
    assert!(counter_value(&second_fifo, "tile_max_bytes").is_some());
    assert!(counter_value(&second_fifo, "oversize_top_1_bytes").is_some());

    // Chunks built under one profile are refused under the other.
    let other_profile = run_elivagar(&[
        "run",
        &pbf_s,
        "--output",
        &out_s,
        "--profile",
        "shortbread-1.1",
        "--tmp-dir",
        &tmp_s,
        "--threads",
        "1",
        "--skip-to",
        "assemble",
    ]);
    assert_eq!(other_profile.status.code(), Some(3), "{other_profile:?}");
    assert!(String::from_utf8_lossy(&other_profile.stderr).contains("profile"));

    let asserted = Command::new(env!("CARGO_BIN_EXE_elivagar"))
        .args([
            "run",
            &pbf_s,
            "--profile",
            "shortbread-1.0",
            "--output",
            &out_s,
            "--tmp-dir",
            &tmp_s,
            "--threads",
            "1",
            "--skip-to",
            "assemble",
            "--locations-on-ways",
        ])
        .output()
        .expect("run resumed header assertion");
    // Raw input must not satisfy a locations assertion on resume; the
    // header refusing it is refused input.
    assert_eq!(asserted.status.code(), Some(65));
    assert!(String::from_utf8_lossy(&asserted.stderr).contains("LocationsOnWays"));
}

/// The exit table in reference/cli.md, for the classes reachable without a
/// real dataset: usage errors, help, and a refused resume.
#[test]
fn exit_codes_follow_the_failure_class() {
    let dir = SCRATCH.dir(module_path!(), "exit_codes_follow_the_failure_class");
    let pbf_path = dir.join("input.osm.pbf");
    write_tiny_pbf(&pbf_path);
    let pbf_s = pbf_path.to_string_lossy().into_owned();
    let out_s = dir.join("out.pmtiles").to_string_lossy().into_owned();
    let tmp_s = dir.join("tmp").to_string_lossy().into_owned();

    assert_eq!(run_elivagar(&["--help"]).status.code(), Some(0));
    assert_eq!(run_elivagar(&["--version"]).status.code(), Some(0));
    assert_eq!(
        run_elivagar(&["run", "--no-such-flag"]).status.code(),
        Some(64)
    );
    let bad_ocean = run_elivagar(&[
        "run",
        &pbf_s,
        "-o",
        &out_s,
        "--profile",
        "shortbread-1.0",
        "--ocean",
        "z0-z3:x.shp",
    ]);
    assert_eq!(bad_ocean.status.code(), Some(64), "{bad_ocean:?}");
    let bad_factor = run_elivagar(&[
        "run",
        &pbf_s,
        "--profile",
        "shortbread-1.0",
        "-o",
        &out_s,
        "--polygon-simplify-factor",
        "100",
    ]);
    assert_eq!(bad_factor.status.code(), Some(64), "{bad_factor:?}");
    let no_profile = run_elivagar(&["run", &pbf_s, "-o", &out_s]);
    assert_eq!(no_profile.status.code(), Some(64), "{no_profile:?}");

    // No checkpoint under the scratch directory: the resume is refused.
    let resume = run_elivagar(&[
        "run",
        &pbf_s,
        "--profile",
        "shortbread-1.0",
        "-o",
        &out_s,
        "--tmp-dir",
        &tmp_s,
        "--threads",
        "1",
        "--skip-to",
        "ocean",
    ]);
    assert_eq!(resume.status.code(), Some(3), "{resume:?}");
}

#[test]
fn skip_to_assemble_fails_on_missing_or_stale_chunk_state() {
    let dir = SCRATCH.dir(
        module_path!(),
        "skip_to_assemble_fails_on_missing_or_stale_chunk_state",
    );
    let pbf_path = dir.join("input.osm.pbf");
    let output_path = dir.join("out.pmtiles");
    let tmp_dir = dir.join("tmp");
    let chunks_dir = tmp_dir.join("sort_chunks");
    std::fs::create_dir_all(&chunks_dir).expect("create chunks dir");
    write_tiny_pbf(&pbf_path);

    // A coherent checkpoint, so every resume guard passes and the flow reaches
    // the chunk-state validation this test is about: the completion record's
    // ocean guard (the run names no --ocean, matching "none"), the input-identity guard (needs
    // this very PBF's hash), and the producer-config guard (must match what
    // the CLI resolves for the flags below).
    //
    // The producer config is generated rather than hand-encoded so it tracks
    // the CLI defaults instead of silently rotting when one of them changes.
    let identity = elivagar::provenance::hash_file(&pbf_path).expect("hash pbf");
    std::fs::write(
        tmp_dir.join("checkpoint.txt"),
        checkpoint_json(&identity.xxh3_128.to_string()).to_string(),
    )
    .expect("write checkpoint");
    // Missing chunk path: checkpoint expects 1 chunk but there are none.
    std::fs::write(tmp_dir.join("chunks_complete.json"), completion_json(1))
        .expect("write chunk completion record");

    let pbf_s = pbf_path.to_string_lossy().into_owned();
    let out_s = output_path.to_string_lossy().into_owned();
    let tmp_s = tmp_dir.to_string_lossy().into_owned();
    let missing = run_elivagar(&[
        "run",
        &pbf_s,
        "--profile",
        "shortbread-1.0",
        "--output",
        &out_s,
        "--tmp-dir",
        &tmp_s,
        "--threads",
        "1",
        "--skip-to",
        "assemble",
    ]);
    assert!(!missing.status.success(), "missing-state run should fail");
    let missing_err = String::from_utf8_lossy(&missing.stderr);
    assert!(missing_err.contains("chunk count mismatch"));

    // Stale chunk path: checkpoint expects 1 chunk but 2 contiguous chunks exist.
    std::fs::write(chunks_dir.join("chunk_0000_z7p00000.bin"), [0u8; 1])
        .expect("write stale chunk 0");
    std::fs::write(chunks_dir.join("chunk_0001_z7p00000.bin"), [0u8; 1])
        .expect("write stale chunk 1");
    std::fs::write(tmp_dir.join("chunks_complete.json"), completion_json(1))
        .expect("rewrite chunk completion record");

    let stale = run_elivagar(&[
        "run",
        &pbf_s,
        "--profile",
        "shortbread-1.0",
        "--output",
        &out_s,
        "--tmp-dir",
        &tmp_s,
        "--threads",
        "1",
        "--skip-to",
        "assemble",
    ]);
    assert!(!stale.status.success(), "stale-state run should fail");
    let stale_err = String::from_utf8_lossy(&stale.stderr);
    assert!(stale_err.contains("chunk count mismatch"));
}

#[test]
fn missing_ref_metrics_emitted_in_full_run_and_omitted_on_skip_to_sort() {
    let dir = SCRATCH.dir(
        module_path!(),
        "missing_ref_metrics_emitted_in_full_run_and_omitted_on_skip_to_sort",
    );
    let pbf_path = dir.join("missing_refs.osm.pbf");
    let output_path = dir.join("out.pmtiles");
    let tmp_dir = dir.join("tmp");
    write_missing_ref_pbf(&pbf_path);

    let pbf_s = pbf_path.to_string_lossy().into_owned();
    let out_s = output_path.to_string_lossy().into_owned();
    let tmp_s = tmp_dir.to_string_lossy().into_owned();

    let first_fifo_path = dir.join("missing-first.fifo");
    let (first, first_fifo) = run_elivagar_with_fifo(
        &[
            "run",
            &pbf_s,
            "--profile",
            "shortbread-1.0",
            "--output",
            &out_s,
            "--tmp-dir",
            &tmp_s,
            "--threads",
            "1",
        ],
        &first_fifo_path,
    );
    assert!(
        first.status.success(),
        "first run failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_err = String::from_utf8_lossy(&first.stderr);
    let missing_ref_counters = [
        ("missing_way_node_refs", "1"),
        ("ways_with_missing_node_refs", "1"),
        ("missing_relation_way_refs", "1"),
        ("relations_with_missing_way_refs", "1"),
        ("relation_non_way_members", "2"),
        ("relation_nested_members", "1"),
    ];
    for &(key, expected) in &missing_ref_counters {
        assert!(!first_err.contains(&format!("{key}=")));
        assert_eq!(
            counter_value(&first_fifo, key),
            Some(expected.to_string()),
            "{key}"
        );
    }

    let second_fifo_path = dir.join("missing-second.fifo");
    let (second, second_fifo) = run_elivagar_with_fifo(
        &[
            "run",
            &pbf_s,
            "--profile",
            "shortbread-1.0",
            "--output",
            &out_s,
            "--tmp-dir",
            &tmp_s,
            "--threads",
            "1",
            "--skip-to",
            "sort",
        ],
        &second_fifo_path,
    );
    assert!(
        second.status.success(),
        "skip-to sort run failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let second_err = String::from_utf8_lossy(&second.stderr);
    assert!(second_err.contains("--- Skipping to sort (using existing chunks) ---"));
    for &(key, _) in &missing_ref_counters {
        assert!(!second_err.contains(&format!("{key}=")));
        assert!(counter_value(&second_fifo, key).is_none(), "{key}");
    }
}
