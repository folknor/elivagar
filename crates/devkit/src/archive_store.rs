//! Durable storage for tilegen PMTiles archives: naming, resolution,
//! admission and retention, in the host's output directory (default
//! `data/tilegen`). Ported from brokkr's `elivagar/archive_store.rs`; the
//! names it constructs, `<dataset>-<variant>-<commit>.pmtiles`, are the ones
//! brokkr wrote, so archives brokkr admitted stay addressable.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::error::DevError;

/// Maximum number of archives tilegen keeps for one `(dataset, variant)`.
pub const TILEGEN_RETENTION: usize = 5;

/// The three values that identify a durable tilegen archive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchiveKey {
    dataset: String,
    variant: String,
    commit: String,
}

impl ArchiveKey {
    /// Construct an archive key, refusing path components in the commit token.
    pub fn new(
        dataset: impl Into<String>,
        variant: impl Into<String>,
        commit: impl Into<String>,
    ) -> Result<Self, DevError> {
        let dataset = dataset.into();
        let variant = variant.into();
        let commit = commit.into();
        if !safe_component(&dataset) || !safe_component(&variant) || !safe_component(&commit) {
            return Err(DevError::Config(
                "PMTiles archive key fields must be non-empty filename components".into(),
            ));
        }
        if commit.contains('-') {
            return Err(DevError::Config(
                "PMTiles archive commit token cannot contain a hyphen".into(),
            ));
        }
        Ok(Self {
            dataset,
            variant,
            commit,
        })
    }

    /// The revision token the archive is named by.
    pub fn commit(&self) -> &str {
        &self.commit
    }

    /// Whether the key names a dirty build's slot.
    pub fn is_dirty(&self) -> bool {
        is_dirty_token(&self.commit)
    }
}

/// Suffix of the slot token a dirty build is admitted under:
/// `<short>+dirty`, one slot per base commit. A clean build is `<short>`
/// alone, so a dirty build can neither replace nor impersonate a clean one.
pub const DIRTY_SUFFIX: &str = "+dirty";

/// Whether a stored token names a dirty build's slot.
pub fn is_dirty_token(token: &str) -> bool {
    token.ends_with(DIRTY_SUFFIX)
}

/// The slot token for a build, from what its provenance records. A build
/// whose dirty flag is unknown has no slot: naming it clean would claim what
/// is unproven, and naming it dirty would let a failed stamp replace a
/// verified dirty build.
pub fn slot_token(built: &BuiltFrom) -> Result<String, DevError> {
    match built.dirty {
        Some(false) => Ok(built.commit.short()),
        Some(true) => Ok(format!("{}{DIRTY_SUFFIX}", built.commit.short())),
        None => Err(DevError::Verify(format!(
            "the build of {} records no dirty flag, so whether it is the commit's code is unknown",
            built.commit.as_str()
        ))),
    }
}

/// An archive [`ArchiveStore::admit`] placed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Admitted {
    pub path: PathBuf,
    /// The slot the archive's own provenance named.
    pub key: ArchiveKey,
    /// What the admitted archive records it was built from.
    pub built: BuiltFrom,
    /// Whether an archive already at the key was replaced.
    pub replaced: bool,
    /// Archives retention removed from the group after admission.
    pub evicted: Vec<PathBuf>,
}

/// One archive of a `(dataset, variant)` group, as the store sees it.
#[derive(Clone, Debug)]
pub struct StoredArchive {
    pub path: PathBuf,
    /// The revision token the archive is named by.
    pub commit: String,
    pub modified: SystemTime,
    pub size: u64,
}

/// Owner of the durable PMTiles archive directory and its naming/retention
/// rules.
#[derive(Clone, Debug)]
pub struct ArchiveStore {
    dir: PathBuf,
}

impl ArchiveStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Construct the only canonical durable archive path.
    pub fn path_for(&self, key: &ArchiveKey) -> PathBuf {
        self.dir.join(format!(
            "{}-{}-{}.pmtiles",
            key.dataset, key.variant, key.commit
        ))
    }

    /// Resolve an explicit file or a configured store key, and check that the
    /// archive found is the build its name claims.
    ///
    /// - `--file` is taken as given.
    /// - A revision names the clean build of that commit, and only it: the
    ///   archive must record `dirty: false` and the commit the revision
    ///   resolves to, in full. A revision that is no longer in git may still
    ///   select a stored archive by its exact token or a unique legacy short
    ///   hash, checked against every digit typed; an unresolvable typo gets a
    ///   git error rather than a misleading "no build" message.
    /// - `<rev>+dirty` names the last dirty build based on that commit, as
    ///   `list` prints it, whatever the working tree holds now.
    /// - No revision names the build of the working tree as it is: the clean
    ///   slot of HEAD for a clean tree, and for a dirty one the dirty slot of
    ///   HEAD whose recorded source digest is the tree's live one, read by
    ///   the build stamp's own recipe. A dirty tree never falls back to the
    ///   clean archive, and a stale dirty build is refused, not checked.
    pub fn resolve(
        &self,
        dataset: &str,
        variant: &str,
        revision: Option<&str>,
        file: Option<&str>,
        build_root: &Path,
    ) -> Result<PathBuf, DevError> {
        if let Some(file) = file {
            let path = PathBuf::from(file);
            if !path.exists() {
                return Err(DevError::Config(format!(
                    "file not found: {}",
                    path.display()
                )));
            }
            return Ok(path);
        }

        match revision {
            Some(revision) => match revision.strip_suffix(DIRTY_SUFFIX) {
                Some(base) => self.resolve_dirty_token(dataset, variant, base, build_root),
                None => self.resolve_clean_revision(dataset, variant, revision, build_root),
            },
            None => self.resolve_working_tree(dataset, variant, build_root),
        }
    }

    fn resolve_clean_revision(
        &self,
        dataset: &str,
        variant: &str,
        revision: &str,
        build_root: &Path,
    ) -> Result<PathBuf, DevError> {
        let (key, want) = self.resolve_revision(dataset, variant, revision, build_root)?;
        let path = self.path_for(&key);
        if !path.exists() {
            return Err(no_build(&key, &path));
        }
        check_slot(&path, &want, false, None)?;
        Ok(path)
    }

    fn resolve_dirty_token(
        &self,
        dataset: &str,
        variant: &str,
        base: &str,
        build_root: &Path,
    ) -> Result<PathBuf, DevError> {
        let (token, want) = match crate::git::resolve_commit(build_root, base) {
            Ok(id) => (id.short(), Want::Exact(id)),
            Err(error) => {
                if !is_hex_token(base) {
                    return Err(DevError::Config(format!(
                        "cannot resolve git revision '{base}': {error}"
                    )));
                }
                let base = base.to_ascii_lowercase();
                (
                    base.chars().take(crate::git::SHORT_HASH_LEN).collect(),
                    Want::Prefix(base),
                )
            }
        };
        let key = ArchiveKey::new(dataset, variant, format!("{token}{DIRTY_SUFFIX}"))?;
        let path = self.path_for(&key);
        if !path.exists() {
            return Err(DevError::Config(format!(
                "no dirty {variant} build based on {token} (looked for {})",
                path.display()
            )));
        }
        check_slot(&path, &want, true, None)?;
        Ok(path)
    }

    fn resolve_working_tree(
        &self,
        dataset: &str,
        variant: &str,
        build_root: &Path,
    ) -> Result<PathBuf, DevError> {
        let live = working_tree(build_root)?;
        let short = live.commit.short();
        let (key, source) = if live.dirty {
            (
                ArchiveKey::new(dataset, variant, format!("{short}{DIRTY_SUFFIX}"))?,
                Some(live.digest.as_str()),
            )
        } else {
            (ArchiveKey::new(dataset, variant, short.clone())?, None)
        };
        let path = self.path_for(&key);
        if !path.exists() {
            if live.dirty {
                return Err(DevError::Config(format!(
                    "no {variant} build of the working tree, which is dirty at {short}; run \
                     `brokkr run tilegen --dataset {dataset} --variant {variant}` first \
                     (looked for {})",
                    path.display()
                )));
            }
            return Err(no_build(&key, &path));
        }
        check_slot(&path, &Want::Exact(live.commit), live.dirty, source).map_err(|e| {
            if live.dirty {
                DevError::Config(format!(
                    "{e}; run `brokkr run tilegen --dataset {dataset} --variant {variant}` to \
                     build the working tree as it is"
                ))
            } else {
                e
            }
        })?;
        Ok(path)
    }

    /// Move one successful tilegen output into the store and apply the
    /// store-owned per-group retention window. The protected directories are
    /// the caller's scratch and tool-temporary directories.
    ///
    /// The key holds the latest admitted archive of its revision: an archive
    /// already at the key is replaced, whatever tilegen block built either,
    /// and the result says so. The key carries no block identity on purpose -
    /// every reader resolves by revision - and each archive records the
    /// contract elivagar built it under in its own metadata.
    ///
    /// The key is derived here, from the incoming archive's own provenance
    /// ([`slot_token`]), so the slot and the replacement policy below read
    /// one description of one file. An archive already at the key that
    /// records a different commit is never replaced: two commits sharing nine
    /// digits would otherwise lose one build before any reader could object.
    /// One that cannot be read is not replaced either, since what it holds is
    /// unknown.
    ///
    /// A clean slot holding a recorded full run of its commit is not replaced
    /// by an archive that records no full run (a `--skip-to` resume, or no
    /// explicit null resume point): that full run is the only archive of the
    /// revision `corpus bless` admits, and a resume would leave the revision
    /// unblessable until a full rerun. Dirty slots stay latest-wins, as the
    /// working-tree resolver needs the slot to hold the live tree's build and
    /// bless admits no dirty build anyway.
    pub fn admit(
        &self,
        scratch_file: &Path,
        dataset: &str,
        variant: &str,
        protected_dirs: &[&Path],
    ) -> Result<Admitted, DevError> {
        let scratch_dir = scratch_file.parent().unwrap_or_else(|| Path::new(""));
        if self.dir.as_path() == scratch_dir || protected_dirs.contains(&self.dir.as_path()) {
            return Err(DevError::Config(format!(
                "output dir {} coincides with elivagar's scratch/tmp dir; set a distinct [<host>].output in brokkr.toml. Output left in {}",
                self.dir.display(),
                scratch_file.display(),
            )));
        }

        if !scratch_file.exists() {
            return Err(DevError::Verify(format!(
                "tilegen exited 0 but wrote no output at {}",
                scratch_file.display()
            )));
        }
        std::fs::create_dir_all(&self.dir).map_err(|error| {
            DevError::Io(io::Error::new(
                error.kind(),
                format!(
                    "failed to create output dir {}: {error}; output left in {}",
                    self.dir.display(),
                    scratch_file.display(),
                ),
            ))
        })?;

        // An unknown commit or dirty flag is fatal rather than a fallback
        // name: no resolver constructs one, so the archive would be
        // unreachable.
        let left = |e: DevError| match e {
            DevError::Verify(m) => {
                DevError::Verify(format!("{m}; output left in {}", scratch_file.display()))
            }
            other => other,
        };
        let built = built_from(scratch_file).map_err(left)?;
        check_stored_profile(&built, scratch_file)?;
        let key = ArchiveKey::new(dataset, variant, slot_token(&built).map_err(left)?)?;
        let destination = self.path_for(&key);
        // Asked before the rename, which replaces silently. Nothing else
        // writes the store while tilegen holds the brokkr lock.
        let replaced = destination.exists();
        if replaced {
            let refuse = |why: String| {
                DevError::Config(format!(
                    "refusing to replace {}: {why}; output left in {}",
                    destination.display(),
                    scratch_file.display()
                ))
            };
            match built_from(&destination) {
                Ok(held) if held.commit == built.commit => {
                    let held_blessable = !key.is_dirty()
                        && held.dirty == Some(false)
                        && held.run == RecordedRun::Full;
                    if held_blessable && built.run != RecordedRun::Full {
                        return Err(refuse(format!(
                            "it holds a full run of {}, and this build {}; corpus bless \
                             admits only the full run, so the slot keeps it (the next \
                             tilegen clears the scratch output)",
                            held.commit.short(),
                            built.run.describe()
                        )));
                    }
                }
                Ok(held) => {
                    return Err(refuse(format!(
                        "it holds a build of {}, a different commit with the same short name",
                        held.commit.as_str()
                    )));
                }
                Err(error) => {
                    return Err(refuse(format!("its provenance cannot be read ({error})")));
                }
            }
        }
        std::fs::rename(scratch_file, &destination).map_err(|error| {
            DevError::Io(io::Error::new(
                error.kind(),
                format!(
                    "failed to move {} to {}: {error}; output left in place",
                    scratch_file.display(),
                    destination.display(),
                ),
            ))
        })?;

        // Retention is best-effort after admission, as a pruning failure must
        // not turn a successfully stored archive into a failed tilegen run.
        let evicted = self
            .prune_group(
                &key.dataset,
                &key.variant,
                key.is_dirty(),
                TILEGEN_RETENTION,
            )
            .unwrap_or_default();
        Ok(Admitted {
            path: destination,
            key,
            built,
            replaced,
            evicted,
        })
    }

    /// What admitting `key` now would evict: the archives retention removes
    /// once the key's slot holds the newest archive of its class. Empty when
    /// the key replaces an existing archive and the class is within the
    /// window.
    pub fn would_evict(&self, key: &ArchiveKey) -> io::Result<Vec<PathBuf>> {
        let target = self.path_for(key);
        let others: Vec<PathBuf> = self
            .class(&key.dataset, &key.variant, key.is_dirty())?
            .into_iter()
            .map(|archive| archive.path)
            .filter(|path| *path != target)
            .collect();
        Ok(others
            .into_iter()
            .skip(TILEGEN_RETENTION.saturating_sub(1))
            .collect())
    }

    /// Remove archives of one class of `(dataset, variant)` beyond the newest
    /// `keep` by modification time, returning the paths removed.
    fn prune_group(
        &self,
        dataset: &str,
        variant: &str,
        dirty: bool,
        keep: usize,
    ) -> io::Result<Vec<PathBuf>> {
        let mut removed = Vec::new();
        for path in self.class(dataset, variant, dirty)?.into_iter().skip(keep) {
            if std::fs::remove_file(&path.path).is_ok() {
                removed.push(path.path);
            }
        }
        Ok(removed)
    }

    /// The archives of one `(dataset, variant)` beyond the newest `keep` of
    /// each class by modification time: what retention, and `clean
    /// --archives --keep N`, remove. Clean and dirty builds are windowed
    /// apart, so a run of dirty builds never evicts a clean archive.
    pub fn prune_candidates(
        &self,
        dataset: &str,
        variant: &str,
        keep: usize,
    ) -> io::Result<Vec<PathBuf>> {
        let mut doomed = Vec::new();
        for dirty in [false, true] {
            doomed.extend(
                self.class(dataset, variant, dirty)?
                    .into_iter()
                    .skip(keep)
                    .map(|archive| archive.path),
            );
        }
        Ok(doomed)
    }

    /// One retention class of a group: its dirty builds, or everything else.
    fn class(&self, dataset: &str, variant: &str, dirty: bool) -> io::Result<Vec<StoredArchive>> {
        Ok(self
            .group(dataset, variant)?
            .into_iter()
            .filter(|archive| is_dirty_token(&archive.commit) == dirty)
            .collect())
    }

    /// Every archive of one `(dataset, variant)`, newest first by
    /// modification time - the order retention ranks by. Only names
    /// [`Self::path_for`] constructs for the group are members, so hand-named
    /// files, the ocean artifact and pre-rename archives never are. Filenames
    /// are never parsed back into keys, since dataset names carry hyphens.
    pub fn group(&self, dataset: &str, variant: &str) -> io::Result<Vec<StoredArchive>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let prefix = archive_prefix(dataset, variant);
        let mut archives = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !Self::matches_name(name, dataset, variant) {
                continue;
            }
            let metadata = entry.metadata()?;
            if !metadata.is_file() {
                continue;
            }
            let commit = name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".pmtiles"))
                .unwrap_or_default()
                .to_owned();
            archives.push(StoredArchive {
                commit,
                modified: metadata.modified()?,
                size: metadata.len(),
                path,
            });
        }
        archives.sort_by_key(|archive| std::cmp::Reverse(archive.modified));
        Ok(archives)
    }

    fn matches_name(file_name: &str, dataset: &str, variant: &str) -> bool {
        file_name
            .strip_prefix(&archive_prefix(dataset, variant))
            .and_then(|rest| rest.strip_suffix(".pmtiles"))
            .is_some_and(|commit| !commit.is_empty() && !commit.contains('-'))
    }

    /// The clean slot a revision selects, and what its archive must record.
    /// The filename only locates a candidate: nine digits can be shared by
    /// two commits, so the archive's own provenance decides.
    fn resolve_revision(
        &self,
        dataset: &str,
        variant: &str,
        revision: &str,
        build_root: &Path,
    ) -> Result<(ArchiveKey, Want), DevError> {
        match crate::git::resolve_commit(build_root, revision) {
            Ok(id) => {
                let fixed = ArchiveKey::new(dataset, variant, id.short())?;
                let key = if self.path_for(&fixed).exists() {
                    fixed
                } else {
                    let commit = self
                        .legacy_archive_token(dataset, variant, id.as_str())
                        .unwrap_or_else(|| id.short());
                    ArchiveKey::new(dataset, variant, commit)?
                };
                Ok((key, Want::Exact(id)))
            }
            Err(error) => {
                // Only a hex token can be checked against a recorded commit,
                // and the store admits nothing else.
                if is_hex_token(revision) {
                    let typed = revision.to_ascii_lowercase();
                    let exact = ArchiveKey::new(dataset, variant, typed.clone())?;
                    if self.path_for(&exact).exists() {
                        return Ok((exact, Want::Prefix(typed)));
                    }
                    if let Some(commit) = self.legacy_archive_token(dataset, variant, &typed) {
                        return Ok((
                            ArchiveKey::new(dataset, variant, commit)?,
                            Want::Prefix(typed),
                        ));
                    }
                }
                Err(DevError::Config(format!(
                    "cannot resolve git revision '{revision}': {error}"
                )))
            }
        }
    }

    fn legacy_archive_token(&self, dataset: &str, variant: &str, full: &str) -> Option<String> {
        let prefix = archive_prefix(dataset, variant);
        let mut found: Vec<String> = std::fs::read_dir(&self.dir)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .filter(|name| Self::matches_name(name, dataset, variant))
            .filter_map(|name| {
                let token = name
                    .strip_prefix(&prefix)?
                    .strip_suffix(".pmtiles")?
                    .to_owned();
                (token.len() >= 4
                    && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && full.starts_with(&token))
                .then_some(token)
            })
            .collect();
        if found.len() == 1 { found.pop() } else { None }
    }
}

/// What the elivagar that wrote an archive was built from, as the archive's
/// own provenance (`elivagar.build.elivagar`) records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltFrom {
    pub commit: crate::git::Commit,
    /// `dirty`; null or absent is `None`.
    pub dirty: Option<bool>,
    /// `source_xxh3_128`, the stamp recipe's digest of the compiled tree.
    pub source: Option<String>,
    /// Whether the archive records a full run.
    pub run: RecordedRun,
    /// `config.profile`, as recorded; absent or not a string is `None`.
    pub profile: Option<String>,
}

/// The only profile the store holds. Slots are keyed by dataset, variant and
/// commit, so a build of another profile would share, and could replace,
/// the Shortbread 1.0 build of the same revision that the corpus gate reads.
/// Until the slot identity carries the profile, admission refuses any other.
pub const STORED_PROFILE: &str = "shortbread-1.0";

/// Refuse a build of any profile but [`STORED_PROFILE`] before it can
/// take or evict a slot.
fn check_stored_profile(built: &BuiltFrom, scratch_file: &Path) -> Result<(), DevError> {
    if built.profile.as_deref() == Some(STORED_PROFILE) {
        return Ok(());
    }
    Err(DevError::Config(format!(
        "refusing to store a build of profile {:?}: the archive store keys slots by \
         dataset, variant and commit only, so it holds {STORED_PROFILE} builds alone; \
         output left in {}",
        built.profile,
        scratch_file.display()
    )))
}

/// What an archive records about how its run began
/// (`elivagar.execution.resumed_from`). Only an explicit null proves a full
/// run. The store's replacement rule and `corpus bless` read it through
/// [`recorded_run`], so the two cannot disagree on what a full run is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedRun {
    /// Explicit null: the run began at the PBF.
    Full,
    /// A `--skip-to` resume, from the named phase.
    Resumed(String),
    /// No resume point recorded, so no full run is proven.
    Unrecorded,
    /// A resume point that is neither null nor a phase name, or metadata
    /// that is not JSON.
    Malformed(String),
}

impl RecordedRun {
    /// The archive's run, completing "this build ...".
    pub fn describe(&self) -> String {
        match self {
            Self::Full => "is a full run".into(),
            Self::Resumed(phase) => format!("was resumed from {phase}"),
            Self::Unrecorded => "records no resume point, so no full run".into(),
            Self::Malformed(what) => format!("records a malformed resume point: {what}"),
        }
    }
}

/// Classify the raw archive metadata's resume point.
pub fn recorded_run(metadata_json: &str) -> RecordedRun {
    let metadata: serde_json::Value = match serde_json::from_str(metadata_json) {
        Ok(value) => value,
        Err(error) => return RecordedRun::Malformed(format!("metadata is not JSON ({error})")),
    };
    match metadata.pointer("/elivagar/execution/resumed_from") {
        Some(serde_json::Value::Null) => RecordedRun::Full,
        Some(serde_json::Value::String(phase)) => RecordedRun::Resumed(phase.clone()),
        Some(other) => RecordedRun::Malformed(other.to_string()),
        None => RecordedRun::Unrecorded,
    }
}

/// Read [`BuiltFrom`] from `archive`.
///
/// This, not the live checkout's HEAD, is what an admitted archive is named
/// by: `brokkr run --with-commit X` runs a binary built from
/// X while HEAD names something else, and naming its output by HEAD would
/// file X's tiles under the wrong revision. Every way of not knowing the
/// commit - no readable metadata, no contract, no build block, the `unknown`
/// stamp a build without git records, anything but a full object id - is an
/// error, never a fallback to HEAD.
pub fn built_from(archive: &Path) -> Result<BuiltFrom, DevError> {
    use elivagar::provenance::{ContractState, extract_contract};

    let refuse = |why: String| {
        DevError::Verify(format!(
            "cannot name {}: {why}; the commit that built it is unknown",
            archive.display()
        ))
    };
    let unreadable =
        |e: elivagar::DecodeError| refuse(format!("unreadable archive metadata ({e})"));
    let metadata = elivagar::archive::Archive::open(archive)
        .map_err(unreadable)?
        .metadata()
        .map_err(unreadable)?;
    let doc = match extract_contract(&metadata) {
        ContractState::Contract(doc) => doc,
        ContractState::Absent => return Err(refuse("no elivagar provenance".into())),
        ContractState::Unavailable(why) => {
            return Err(refuse(format!("provenance unavailable ({why})")));
        }
        ContractState::Invalid => return Err(refuse("invalid provenance".into())),
        ContractState::UnknownSchema(schema) => {
            return Err(refuse(format!("unknown provenance schema {schema}")));
        }
        ContractState::Incomplete(field) => {
            return Err(refuse(format!("provenance has no {field}")));
        }
    };
    let repo = doc.build.get("elivagar");
    let commit = repo
        .and_then(|repo| repo.get("commit")?.as_str())
        .ok_or_else(|| refuse("provenance records no build.elivagar.commit".into()))?;
    let commit = crate::git::Commit::parse(commit)
        .map_err(|e| refuse(format!("build.elivagar.commit is {commit:?} ({e})")))?;
    Ok(BuiltFrom {
        commit,
        dirty: repo.and_then(|repo| repo.get("dirty")?.as_bool()),
        source: repo
            .and_then(|repo| repo.get("source_xxh3_128")?.as_str())
            .map(str::to_owned),
        run: recorded_run(&metadata),
        profile: doc
            .config
            .get("profile")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    })
}

/// What a resolved archive must record as its commit.
enum Want {
    /// The full commit a revision resolved to in git.
    Exact(crate::git::Commit),
    /// Every hex digit typed, for a revision git no longer knows.
    Prefix(String),
}

/// Refuse an archive whose provenance is not the build its slot claims:
/// the wanted commit, the slot's dirty flag, and for the working tree's
/// dirty build the live source digest.
fn check_slot(path: &Path, want: &Want, dirty: bool, source: Option<&str>) -> Result<(), DevError> {
    let refuse = |why: String| {
        DevError::Config(format!(
            "{} is not the build its name claims: {why}; address it with --file to use it anyway",
            path.display()
        ))
    };
    let held = built_from(path).map_err(|e| refuse(e.to_string()))?;
    let matches = match want {
        Want::Exact(id) => held.commit == *id,
        Want::Prefix(typed) => held.commit.as_str().starts_with(typed.as_str()),
    };
    if !matches {
        return Err(refuse(format!(
            "it records commit {}",
            held.commit.as_str()
        )));
    }
    if held.dirty != Some(dirty) {
        let recorded = match held.dirty {
            Some(true) => "dirty",
            Some(false) => "clean",
            None => "of unknown dirtiness",
        };
        return Err(refuse(format!("it records a {recorded} build")));
    }
    if let Some(live) = source
        && held.source.as_deref() != Some(live)
    {
        return Err(refuse(format!(
            "it was built from source {}, the working tree is {live}",
            held.source.as_deref().unwrap_or("unrecorded")
        )));
    }
    Ok(())
}

fn no_build(key: &ArchiveKey, path: &Path) -> DevError {
    DevError::Config(format!(
        "no {} build for {}; run `brokkr run --with-commit {} \
         tilegen --dataset {} --variant {}` first (looked for {})",
        key.variant,
        key.commit,
        key.commit,
        key.dataset,
        key.variant,
        path.display()
    ))
}

fn is_hex_token(token: &str) -> bool {
    token.len() >= 4 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The working tree at `root` as a build would stamp it.
pub struct WorkingTree {
    pub commit: crate::git::Commit,
    pub dirty: bool,
    pub digest: String,
}

/// Read the working tree with the build stamp's recipe and its git context
/// (inherited `GIT_*` variables removed). The recipe pins its passes to one
/// commit and refuses a HEAD that moved, so the commit and digest describe one
/// state, exactly as the build stamp records them.
pub fn working_tree(root: &Path) -> Result<WorkingTree, DevError> {
    use crate::source_identity::{self, Layout};

    let fail = |why: String| {
        DevError::Config(format!(
            "cannot read the working tree at {}: {why}",
            root.display()
        ))
    };
    let inputs = crate::source_inputs::parse(crate::source_inputs::SOURCE_INPUTS_TEXT)
        .map_err(|e| fail(format!("source inputs: {e}")))?;
    match source_identity::layout(root, &inputs).map_err(fail)? {
        Layout::Git => {}
        Layout::Tree => return Err(fail("not a git checkout".into())),
    }
    let reading = source_identity::read(root, &root.join("Cargo.lock"), Layout::Git, &inputs)
        .map_err(fail)?;
    let commit = reading
        .commit
        .as_deref()
        .ok_or_else(|| fail("the git reading named no commit".into()))?;
    Ok(WorkingTree {
        commit: crate::git::Commit::parse(commit).map_err(fail)?,
        dirty: reading.dirty.unwrap_or(true),
        digest: reading.digest,
    })
}

fn archive_prefix(dataset: &str, variant: &str) -> String {
    format!("{dataset}-{variant}-")
}

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains('\0')
}

#[cfg(test)]
mod tests {
    use super::{ArchiveKey, ArchiveStore};
    use std::path::Path;

    // Ported from brokkr's datasets/tests.rs.
    #[test]
    fn archive_matcher_accepts_only_constructed_names() {
        let store = ArchiveStore::new(Path::new("/out"));
        let key = ArchiveKey::new("north-america", "raw", "abc1234").expect("key");
        let name = store.path_for(&key);
        let file = name.file_name().and_then(|f| f.to_str()).expect("name");
        assert!(ArchiveStore::matches_name(file, "north-america", "raw"));
        // A split that constructs the same name is the same group by
        // definition - and prunes it identically. Not a bleed.
        assert!(ArchiveStore::matches_name(file, "north", "america-raw"));
        assert!(!ArchiveStore::matches_name(
            "ocean-tiles.pmtiles",
            "ocean",
            "raw"
        ));
        // The pre-rename `<dataset>-<commit>` form.
        assert!(!ArchiveStore::matches_name(
            "denmark-abc1234.pmtiles",
            "denmark",
            "raw"
        ));
        assert!(!ArchiveStore::matches_name(
            "denmark-raw-.pmtiles",
            "denmark",
            "raw"
        ));
        assert!(!ArchiveStore::matches_name(
            "denmark-raw-abc1234.pmtiles.tmp",
            "denmark",
            "raw"
        ));
    }

    #[test]
    fn archive_matcher_does_not_let_a_variant_claim_its_dash_extension() {
        assert!(ArchiveStore::matches_name(
            "denmark-raw-fast-abc1234.pmtiles",
            "denmark",
            "raw-fast"
        ));
        assert!(!ArchiveStore::matches_name(
            "denmark-raw-fast-abc1234.pmtiles",
            "denmark",
            "raw"
        ));
    }
}
