//! Shared integration-test helpers.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

brokkr_test_scratch::declare!(SCRATCH, root = "../..");

/// A fresh, empty, canonical directory unique to `name` in this test target.
pub fn scratch(name: &str) -> PathBuf {
    SCRATCH.dir(module_path!(), name)
}

pub fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(path, text).expect("write file");
}

/// Run git in `repo` with a fixed identity, panicking on failure.
pub fn git(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=devkit-test",
            "-c",
            "user.email=devkit-test@invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(repo)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Write a one-tile PMTiles archive at `path` whose metadata is `metadata`
/// verbatim. The tile payload is opaque bytes: nothing here decodes it.
pub fn write_archive(path: &Path, metadata: &str) {
    use elivagar::archive::{LonLatBbox, MapCenter, PmtilesConfig, PmtilesWriter};
    let config = PmtilesConfig::new(
        0,
        0,
        LonLatBbox {
            west: 0.0,
            south: 0.0,
            east: 1.0,
            north: 1.0,
        },
        MapCenter {
            lon: 0.0,
            lat: 0.0,
            zoom: 0,
        },
    )
    .expect("archive config");
    let mut writer = PmtilesWriter::new(config);
    writer.add_tile(0, 0, 0, b"tile").expect("add tile");
    writer.set_metadata_verbatim(metadata.to_owned());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    writer.write_to(path).expect("write archive");
}

/// Archive metadata whose provenance records `commit` as the elivagar build.
pub fn provenance_metadata(commit: &str) -> String {
    build_metadata(commit, "false", "null")
}

/// Archive metadata recording `commit` with a raw JSON `dirty` value and
/// `source_xxh3_128` value.
pub fn build_metadata(commit: &str, dirty: &str, source: &str) -> String {
    format!(
        r#"{{"elivagar":{{"schema":1,"input":{{}},"config":{{"profile":"shortbread-1.0"}},"build":{{"elivagar":{{"commit":"{commit}","dirty":{dirty},"source_xxh3_128":{source}}}}}}}}}"#
    )
}

/// Archive metadata recording `commit`, a raw JSON `dirty` value and a raw
/// JSON `execution.resumed_from` value (`null` for a full run).
pub fn run_metadata(commit: &str, dirty: &str, resumed_from: &str) -> String {
    format!(
        r#"{{"elivagar":{{"schema":1,"input":{{}},"config":{{"profile":"shortbread-1.0"}},"build":{{"elivagar":{{"commit":"{commit}","dirty":{dirty},"source_xxh3_128":null}}}},"execution":{{"resumed_from":{resumed_from}}}}}}}"#
    )
}

/// Initialise a repo at `dir` with `count` empty commits; returns their full
/// ids, oldest first. Every untracked file is ignored, so the fixture files a
/// test writes beside the repo leave its working tree clean; a test that
/// wants a dirty tree commits a file and edits it.
pub fn repo_with_commits(dir: &Path, count: usize) -> Vec<String> {
    git(dir, &["init", "--quiet"]);
    write(&dir.join(".git/info/exclude"), "*\n");
    (0..count)
        .map(|i| {
            git(
                dir,
                &["commit", "--quiet", "--allow-empty", "-m", &format!("c{i}")],
            );
            git(dir, &["rev-parse", "HEAD"])
        })
        .collect()
}
