//! The durable archive store: naming, resolution, admission and retention.

mod common;

use std::path::Path;
use std::time::{Duration, SystemTime};

use common::{
    build_metadata, provenance_metadata, repo_with_commits, run_metadata, scratch, write,
    write_archive,
};
use elivagar_devkit::DevError;
use elivagar_devkit::archive_store::{
    self, ArchiveKey, ArchiveStore, RecordedRun, TILEGEN_RETENTION,
};
use elivagar_devkit::git;

const FULL: &str = "abc123def0123456789abcdef0123456789abcde";

fn commit(full: &str) -> git::Commit {
    git::Commit::parse(full).expect("commit")
}

fn message<T: std::fmt::Debug>(result: Result<T, DevError>) -> String {
    match result {
        Err(DevError::Config(message)) => message,
        Err(other) => panic!("expected a config error, got {other}"),
        Ok(value) => panic!("expected a config error, got {value:?}"),
    }
}

fn key(dataset: &str, variant: &str, commit: &str) -> ArchiveKey {
    ArchiveKey::new(dataset, variant, commit).expect("key")
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read store")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn set_mtime(path: &Path, secs: u64) {
    let file = std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open");
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .expect("set mtime");
}

#[test]
fn key_refuses_unsafe_components_and_hyphenated_commits() {
    for (d, v, c) in [
        ("", "raw", "abc"),
        ("dk", "", "abc"),
        ("dk", "raw", ""),
        ("..", "raw", "abc"),
        (".", "raw", "abc"),
        ("a/b", "raw", "abc"),
        ("dk", "r\\w", "abc"),
        ("dk", "raw", "a\0b"),
    ] {
        let m = message(ArchiveKey::new(d, v, c));
        assert!(
            m.contains("non-empty filename components"),
            "{d:?} {v:?} {c:?}: {m}"
        );
    }
    let m = message(ArchiveKey::new("dk", "raw", "abc-def"));
    assert!(m.contains("cannot contain a hyphen"), "{m}");
    // Hyphens in dataset and variant are fine.
    assert_eq!(key("north-america", "raw-fast", "abc").commit(), "abc");
}

#[test]
fn path_for_is_dataset_variant_commit() {
    let store = ArchiveStore::new("/out");
    assert_eq!(
        store.path_for(&key("denmark", "locations", "0123456789")),
        Path::new("/out/denmark-locations-0123456789.pmtiles")
    );
}

#[test]
fn commit_short_is_nine_hex_digits() {
    let root = scratch("store-git-short");
    let ids = repo_with_commits(&root, 1);
    let head = git::head(&root).expect("head");
    assert_eq!(head.as_str(), ids[0]);
    assert_eq!(head.short(), ids[0][..git::SHORT_HASH_LEN]);
    assert_eq!(head.short().len(), 9);
    assert_eq!(git::resolve_commit(&root, "HEAD").expect("rev"), head);
    let m = message(git::resolve_commit(&root, "nope"));
    assert!(m.contains("does not name a commit"), "{m}");
}

#[test]
fn admit_moves_and_reports_replacement() {
    let root = scratch("store-admit");
    let scratch_file = root.join("scratch/out.pmtiles");
    let store = ArchiveStore::new(root.join("store"));

    write_archive(&scratch_file, &provenance_metadata(FULL));
    let first = store.admit(&scratch_file, "dk", "raw", &[]).expect("admit");
    assert_eq!(first.path, root.join("store/dk-raw-abc123def.pmtiles"));
    assert_eq!(first.key, key("dk", "raw", "abc123def"));
    assert_eq!(first.built.commit, commit(FULL));
    assert!(!first.replaced);
    assert!(!scratch_file.exists());

    write_archive(&scratch_file, &provenance_metadata(FULL));
    let second = store.admit(&scratch_file, "dk", "raw", &[]).expect("admit");
    assert!(second.replaced);
    assert_eq!(names(&root.join("store")), vec!["dk-raw-abc123def.pmtiles"]);

    // Another commit sharing the nine digits never replaces it.
    let other = "abc123def9999999999999999999999999999999";
    write_archive(&scratch_file, &provenance_metadata(other));
    let m = message(store.admit(&scratch_file, "dk", "raw", &[]));
    assert!(
        m.contains("a different commit with the same short name"),
        "{m}"
    );
    assert!(
        scratch_file.exists(),
        "refusal must leave the output in place"
    );
}

#[test]
fn a_resume_never_replaces_a_clean_full_run() {
    let root = scratch("store-admit-resume");
    let scratch_file = root.join("scratch/out.pmtiles");
    let store = ArchiveStore::new(root.join("store"));
    let held = root.join("store/dk-raw-abc123def.pmtiles");

    // A resume into an empty clean slot is admitted, and a full run
    // replaces it.
    write_archive(&scratch_file, &run_metadata(FULL, "false", r#""assemble""#));
    store
        .admit(&scratch_file, "dk", "raw", &[])
        .expect("resume");
    write_archive(&scratch_file, &run_metadata(FULL, "false", "null"));
    let full = store.admit(&scratch_file, "dk", "raw", &[]).expect("full");
    assert!(full.replaced);
    assert_eq!(full.built.run, RecordedRun::Full);

    // Neither a resume nor a run that records no resume point replaces the
    // full run; both stay in scratch, and the full run stays in the slot.
    for metadata in [
        run_metadata(FULL, "false", r#""assemble""#),
        provenance_metadata(FULL),
    ] {
        write_archive(&scratch_file, &metadata);
        let m = message(store.admit(&scratch_file, "dk", "raw", &[]));
        assert!(m.contains("it holds a full run of abc123def"), "{m}");
        assert!(
            scratch_file.exists(),
            "refusal must leave the output in place"
        );
        assert_eq!(
            archive_store::built_from(&held).expect("held").run,
            RecordedRun::Full
        );
    }

    // Dirty slots stay latest-wins: a resume of a later tree replaces a
    // full dirty run, as the working-tree resolver needs the live build.
    write_archive(&scratch_file, &run_metadata(FULL, "true", "null"));
    store
        .admit(&scratch_file, "dk", "raw", &[])
        .expect("dirty full");
    write_archive(&scratch_file, &run_metadata(FULL, "true", r#""sort""#));
    let resumed = store
        .admit(&scratch_file, "dk", "raw", &[])
        .expect("dirty resume");
    assert!(resumed.replaced);
    assert_eq!(resumed.key, key("dk", "raw", "abc123def+dirty"));
    assert_eq!(resumed.built.run, RecordedRun::Resumed("sort".into()));
}

#[test]
fn admit_refusals() {
    let root = scratch("store-admit-refuse");
    let scratch_file = root.join("scratch/out.pmtiles");
    write(&scratch_file, "x");

    let same = ArchiveStore::new(root.join("scratch"));
    let m = message(same.admit(&scratch_file, "dk", "raw", &[]));
    assert!(
        m.contains("coincides with elivagar's scratch/tmp dir"),
        "{m}"
    );

    let tmp = root.join("tmp");
    let protected = ArchiveStore::new(&tmp);
    let m = message(protected.admit(&scratch_file, "dk", "raw", &[tmp.as_path()]));
    assert!(m.contains("coincides"), "{m}");
    assert!(
        scratch_file.exists(),
        "refusal must leave the output in place"
    );

    let store = ArchiveStore::new(root.join("store"));
    match store.admit(&root.join("scratch/none.pmtiles"), "dk", "raw", &[]) {
        Err(DevError::Verify(m)) => assert!(m.contains("wrote no output"), "{m}"),
        other => panic!("expected a verify error, got {other:?}"),
    }
    // Unknown provenance is named, and the output is left where it is.
    match store.admit(&scratch_file, "dk", "raw", &[]) {
        Err(DevError::Verify(m)) => assert!(m.contains("output left in"), "{m}"),
        other => panic!("expected a verify error, got {other:?}"),
    }
    assert!(scratch_file.exists());
}

#[test]
fn retention_keeps_newest_per_dataset_variant_only() {
    let root = scratch("store-retention");
    let dir = root.join("store");
    let store = ArchiveStore::new(&dir);
    // Bystanders that must survive: a dash-extended variant, another
    // dataset, a non-archive, the pre-rename name form.
    for name in [
        "dk-raw-fast-old.pmtiles",
        "se-raw-old.pmtiles",
        "ocean-tiles.pmtiles",
        "dk-old.pmtiles",
    ] {
        write(&dir.join(name), "x");
        set_mtime(&dir.join(name), 1);
    }
    // Pre-existing group members with ascending mtimes.
    for i in 0..TILEGEN_RETENTION {
        let path = dir.join(format!("dk-raw-c{i}.pmtiles"));
        write(&path, "x");
        set_mtime(&path, 100 + i as u64);
    }
    // The forecast names the oldest member, and replacing a member that is
    // already stored evicts nothing.
    let oldest = dir.join("dk-raw-c0.pmtiles");
    assert_eq!(
        store
            .would_evict(&key("dk", "raw", "new"))
            .expect("forecast"),
        vec![oldest.clone()]
    );
    assert!(
        store
            .would_evict(&key("dk", "raw", "c2"))
            .expect("forecast")
            .is_empty()
    );
    let listed: Vec<String> = store
        .group("dk", "raw")
        .expect("group")
        .into_iter()
        .map(|a| a.commit)
        .collect();
    let newest_first: Vec<String> = (0..TILEGEN_RETENTION)
        .rev()
        .map(|i| format!("c{i}"))
        .collect();
    assert_eq!(listed, newest_first);

    // Dirty builds are windowed apart: a full dirty class neither counts
    // against the clean one nor is evicted by a clean admission.
    for i in 0..TILEGEN_RETENTION {
        let path = dir.join(format!("dk-raw-d{i}+dirty.pmtiles"));
        write(&path, "x");
        set_mtime(&path, 200 + i as u64);
    }
    assert_eq!(
        store
            .would_evict(&key("dk", "raw", "new+dirty"))
            .expect("forecast"),
        vec![dir.join("dk-raw-d0+dirty.pmtiles")]
    );

    let scratch_file = root.join("scratch/out.pmtiles");
    write_archive(&scratch_file, &provenance_metadata(FULL));
    let admitted = store.admit(&scratch_file, "dk", "raw", &[]).expect("admit");
    assert!(admitted.path.exists());
    assert_eq!(admitted.evicted, vec![oldest]);
    let mut expected: Vec<String> = vec![
        "dk-old.pmtiles".into(),
        "dk-raw-c1.pmtiles".into(),
        "dk-raw-c2.pmtiles".into(),
        "dk-raw-c3.pmtiles".into(),
        "dk-raw-c4.pmtiles".into(),
        "dk-raw-d0+dirty.pmtiles".into(),
        "dk-raw-d1+dirty.pmtiles".into(),
        "dk-raw-d2+dirty.pmtiles".into(),
        "dk-raw-d3+dirty.pmtiles".into(),
        "dk-raw-d4+dirty.pmtiles".into(),
        "dk-raw-abc123def.pmtiles".into(),
        "dk-raw-fast-old.pmtiles".into(),
        "ocean-tiles.pmtiles".into(),
        "se-raw-old.pmtiles".into(),
    ];
    expected.sort();
    assert_eq!(names(&dir), expected);
}

#[test]
fn resolve_explicit_file() {
    let root = scratch("store-resolve-file");
    let store = ArchiveStore::new(root.join("store"));
    let file = root.join("any.pmtiles");
    write(&file, "x");
    let f = file.display().to_string();
    assert_eq!(
        store
            .resolve("dk", "raw", None, Some(&f), &root)
            .expect("file"),
        file
    );
    let missing = root.join("missing.pmtiles").display().to_string();
    let m = message(store.resolve("dk", "raw", None, Some(&missing), &root));
    assert!(m.contains("file not found"), "{m}");
}

#[test]
fn resolve_by_head_and_by_revision() {
    let root = scratch("store-resolve-rev");
    let ids = repo_with_commits(&root, 2);
    let store = ArchiveStore::new(root.join("store"));
    let old = root.join(format!("store/dk-raw-{}.pmtiles", &ids[0][..9]));
    let head = root.join(format!("store/dk-raw-{}.pmtiles", &ids[1][..9]));

    let m = message(store.resolve("dk", "raw", None, None, &root));
    assert!(
        m.contains("no raw build for") && m.contains(&ids[1][..9]),
        "{m}"
    );

    write_archive(&old, &provenance_metadata(&ids[0]));
    write_archive(&head, &provenance_metadata(&ids[1]));
    assert_eq!(
        store.resolve("dk", "raw", None, None, &root).expect("head"),
        head
    );
    assert_eq!(
        store
            .resolve("dk", "raw", Some("HEAD~1"), None, &root)
            .expect("rev"),
        old
    );
    assert_eq!(
        store
            .resolve("dk", "raw", Some(&ids[0]), None, &root)
            .expect("full id"),
        old
    );
    // The wrong variant fails at resolution.
    let m = message(store.resolve("dk", "locations", None, None, &root));
    assert!(m.contains("no locations build"), "{m}");
}

#[test]
fn resolve_legacy_short_token_for_a_known_commit() {
    let root = scratch("store-resolve-legacy");
    let ids = repo_with_commits(&root, 1);
    let store = ArchiveStore::new(root.join("store"));
    // An archive named by a seven-digit `--short` hash before the fixed width.
    let legacy = root.join(format!("store/dk-raw-{}.pmtiles", &ids[0][..7]));
    write_archive(&legacy, &provenance_metadata(&ids[0]));
    assert_eq!(
        store
            .resolve("dk", "raw", Some("HEAD"), None, &root)
            .expect("legacy"),
        legacy
    );

    // Two candidate prefixes are ambiguous: fall back to the fixed name.
    write(
        &root.join(format!("store/dk-raw-{}.pmtiles", &ids[0][..8])),
        "x",
    );
    let m = message(store.resolve("dk", "raw", Some("HEAD"), None, &root));
    assert!(
        m.contains(&format!("no raw build for {}", &ids[0][..9])),
        "{m}"
    );
}

#[test]
fn resolve_tokens_for_revisions_git_no_longer_knows() {
    let root = scratch("store-resolve-gone");
    repo_with_commits(&root, 1);
    let store = ArchiveStore::new(root.join("store"));
    let gone = "deadbeef1234aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    write_archive(
        &root.join("store/dk-raw-deadbeef1.pmtiles"),
        &provenance_metadata(gone),
    );
    write(&root.join("store/dk-raw-mytag.pmtiles"), "x");

    // Exact token match.
    assert_eq!(
        store
            .resolve("dk", "raw", Some("deadbeef1"), None, &root)
            .expect("exact"),
        root.join("store/dk-raw-deadbeef1.pmtiles")
    );
    // A unique legacy short hash: a longer typed revision whose prefix is a
    // stored token, checked against every digit typed.
    assert_eq!(
        store
            .resolve("dk", "raw", Some("deadbeef1234"), None, &root)
            .expect("legacy"),
        root.join("store/dk-raw-deadbeef1.pmtiles")
    );
    let m = message(store.resolve("dk", "raw", Some("deadbeef1235"), None, &root));
    assert!(m.contains(&format!("records commit {gone}")), "{m}");
    // A non-hex token cannot be checked against a commit, so it is no
    // selector; the store never admits one.
    let m = message(store.resolve("dk", "raw", Some("mytag"), None, &root));
    assert!(m.contains("cannot resolve git revision 'mytag'"), "{m}");
    // A dirty token git no longer knows resolves by its digits too.
    write_archive(
        &root.join("store/dk-raw-deadbeef1+dirty.pmtiles"),
        &build_metadata(gone, "true", "null"),
    );
    assert_eq!(
        store
            .resolve("dk", "raw", Some("deadbeef1+dirty"), None, &root)
            .expect("dirty token"),
        root.join("store/dk-raw-deadbeef1+dirty.pmtiles")
    );
    // An unresolvable typo gets the git error, not "no build".
    let m = message(store.resolve("dk", "raw", Some("typo"), None, &root));
    assert!(m.contains("cannot resolve git revision 'typo'"), "{m}");
    let m = message(store.resolve("dk", "raw", Some("a-b"), None, &root));
    assert!(m.contains("cannot resolve git revision"), "{m}");
}
