//! The slice of brokkr's host configuration elivagar's tools need: where the
//! project root is, the selected host's data, scratch and tilegen output
//! directories, and the host table itself (its tilegen blocks and datasets).
//!
//! Composition follows brokkr's rules for tables, as nidhogg's devkit does:
//! `brokkr.toml` and its recursive includes are merged with an included file
//! merged before the file that includes it, so the includer wins, and tables
//! merge key by key. Host selection and path resolution follow brokkr's rules
//! and are held to them by brokkr's conformance fixtures, vendored under
//! `tests/fixtures/brokkr-host/`: the host is picked by the `uname` nodename
//! unless named, as `[host.<name>]` or the legacy `[<name>]` (never a
//! reserved section), one host in both spellings is refused, and an
//! unconfigured host gets brokkr's defaults. Paths are joined to the root
//! without folding `..`, so a symlink is followed before it. The user-wide brokkr config is not read: brokkr refuses
//! host tables there, so it cannot change anything resolved here.
//!
//! All checked-in hosts set `scratch` to `data/scratch`. Brokkr puts each
//! bench iteration under `<scratch>/bench-iterations/` and releases its
//! directory when the iteration ends. The tilegen bench gives elivagar a
//! `--tmp-dir` inside that iteration. This keeps iteration files clear of
//! the shared plain-run `--tmp-dir` (`<data>/tilegen_tmp`, here
//! `data/tilegen_tmp`), which elivagar clears at the start of every full run.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::error::DevError;

/// brokkr's defaults for a host that does not set them.
const DEFAULT_DATA: &str = "data";
const DEFAULT_SCRATCH: &str = "data/scratch";
const DEFAULT_OUTPUT: &str = "data/tilegen";
/// brokkr's per-project state directory, holding the corpus sort spill.
const PROJECT_STATE_DIR: &str = ".brokkr";
/// Where `mutate` puts a calibrand by default, under the data dir.
/// `elivagar-devkit clean` clears it.
const CORPUS_CALIBRAND_DIR: &str = "corpus-calibrands";
/// The `--tmp-dir` tilegen passes elivagar, under the data dir.
const TILEGEN_TMP_DIR: &str = "tilegen_tmp";
/// tilegen's scratch output, under the scratch dir, before admission.
const TILEGEN_SCRATCH_OUTPUT: &str = "bench-self-output.pmtiles";

/// Resolved paths for one host.
#[derive(Debug)]
pub struct Paths {
    /// The directory holding `brokkr.toml`: the repo root, where the
    /// committed corpus lives and git is asked.
    pub root: PathBuf,
    /// The hostname the host table was selected by.
    pub hostname: String,
    /// Which host table, if any, `hostname` selected.
    pub selection: HostSelection,
    pub data_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub output_dir: PathBuf,
    /// The selected host's composed table, empty for an unconfigured host.
    pub host: toml::Table,
}

impl Paths {
    /// Spill directory for the corpus digest's external sort, the same one
    /// brokkr used.
    pub fn corpus_sort_dir(&self) -> PathBuf {
        self.root.join(PROJECT_STATE_DIR).join("corpus-sort")
    }

    pub fn corpus_calibrands(&self) -> PathBuf {
        self.data_dir.join(CORPUS_CALIBRAND_DIR)
    }

    /// elivagar's `--tmp-dir`. elivagar empties it at every run start.
    pub fn tilegen_tmp(&self) -> PathBuf {
        self.data_dir.join(TILEGEN_TMP_DIR)
    }

    /// Where tilegen writes its archive before admission into the store.
    pub fn tilegen_scratch_output(&self) -> PathBuf {
        self.scratch_dir.join(TILEGEN_SCRATCH_OUTPUT)
    }
}

/// How the hostname selected a host table, in brokkr's terms. The two
/// outcomes without a table both get brokkr's path defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostSelection {
    /// The selected table's key path: `["host", name]` or `[name]`.
    Matched { section: Vec<String> },
    /// The config declares no host tables.
    NoSections,
    /// The config declares host tables, sorted here, and none is this host.
    Unmatched { configured: Vec<String> },
}

/// Top-level sections brokkr reserves, so a table under one of these names is
/// never a legacy `[<hostname>]` table: brokkr's `SECTIONS` plus its
/// project-owned section keys. A host with one of these names uses
/// `[host.<name>]`. Kept in step with brokkr by its selection fixtures, which
/// `tests/config.rs` runs.
const RESERVED_SECTIONS: &[&str] = &[
    "project",
    "include",
    "host",
    "dependency_rule",
    "check",
    "test",
    "quarantine",
    "capture_env",
    "gremlins",
    "header",
    "textlint",
    "textlint_preset",
    "script_check",
    "manifest",
    "rustdoc",
    "deps",
    "clippy",
    "lints",
    "bin",
    "member_check",
    "fixture_lint",
    "disable_toolchain",
    "cargo_env",
    "bench",
    "bench_params",
    "data",
    "litehtml",
    "sluggrs",
    "ratatoskr",
    "piners",
    "dellingr",
    "mogwai",
];

struct HostSection<'a> {
    name: &'a str,
    section: Vec<String>,
    table: &'a toml::Table,
}

/// Whether top-level `key` is a legacy host table. Value keys brokkr claims
/// (`strip_rustflags`, `install`, ...) are never tables when brokkr uses
/// them, so only tables count and the value-key list is not needed here.
/// brokkr reads `[program]` as a host when it parses as a host config; its
/// named-program entries are subtables carrying `bin` or `command`, which no
/// host field has, so that is the test here.
fn is_legacy_host(key: &str, value: &toml::Value) -> bool {
    let Some(table) = value.as_table() else {
        return false;
    };
    if key == "program" {
        return !table.values().any(|entry| {
            entry
                .as_table()
                .is_some_and(|e| e.contains_key("bin") || e.contains_key("command"))
        });
    }
    !RESERVED_SECTIONS.contains(&key)
}

/// Every host table in the composed config. A hostname declared both as
/// `[host.<name>]` and `[<name>]` is refused, as brokkr refuses it.
fn host_sections(table: &toml::Table) -> Result<Vec<HostSection<'_>>, DevError> {
    let mut out = Vec::new();
    if let Some(value) = table.get("host") {
        let hosts = value
            .as_table()
            .ok_or_else(|| config("[host] must be a table keyed by hostname"))?;
        for (name, value) in hosts {
            let host = value
                .as_table()
                .ok_or_else(|| config(format!("[host.{name}] must be a host table")))?;
            out.push(HostSection {
                name,
                section: vec!["host".to_owned(), name.clone()],
                table: host,
            });
        }
    }
    for (name, value) in table {
        if !is_legacy_host(name, value) {
            continue;
        }
        if out.iter().any(|h| h.name == name) {
            return Err(config(format!(
                "host '{name}' is configured both as [{name}] and [host.{name}]; keep one spelling"
            )));
        }
        let host = value.as_table().expect("is_legacy_host admits tables only");
        out.push(HostSection {
            name,
            section: vec![name.clone()],
            table: host,
        });
    }
    Ok(out)
}

/// The kernel's nodename, as brokkr reads it: `uname`, untrimmed, UTF-8.
fn kernel_hostname() -> Result<String, DevError> {
    let mut uts = std::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname writes a valid, aligned utsname out-parameter.
    if unsafe { libc::uname(uts.as_mut_ptr()) } != 0 {
        return Err(config(format!(
            "reading the kernel hostname: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: a successful uname initialized the structure.
    let uts = unsafe { uts.assume_init() };
    let bytes = uts.nodename.map(|byte| byte.to_ne_bytes()[0]);
    let name = std::ffi::CStr::from_bytes_until_nul(&bytes)
        .map_err(|_| config("kernel hostname is not null-terminated"))?;
    name.to_str()
        .map(str::to_owned)
        .map_err(|e| config(format!("kernel hostname is not utf-8: {e}")))
}

fn config(message: impl Into<String>) -> DevError {
    DevError::Config(message.into())
}

/// Find `brokkr.toml` (the working directory or its parent), compose it and
/// resolve `host` (default: the kernel hostname).
pub fn load(host: Option<&str>) -> Result<Paths, DevError> {
    load_from(&find_project_file()?, host)
}

/// Compose `project_file` and its includes and resolve `host` (default: the
/// kernel hostname). [`load`] is this with the file found from the working
/// directory.
pub fn load_from(project_file: &Path, host: Option<&str>) -> Result<Paths, DevError> {
    let parent = project_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root =
        std::fs::canonicalize(parent).map_err(|e| config(format!("{}: {e}", parent.display())))?;
    let mut table = toml::Table::new();
    let mut stack = Vec::new();
    let mut seen = BTreeSet::new();
    visit(project_file, &mut stack, &mut seen, &mut table)?;

    let hostname = match host {
        Some(h) => h.to_owned(),
        None => kernel_hostname()?,
    };
    let hosts = host_sections(&table)?;
    let (selection, host_table) = match hosts.iter().find(|h| h.name == hostname) {
        Some(h) => (
            HostSelection::Matched {
                section: h.section.clone(),
            },
            Some(h.table),
        ),
        None if hosts.is_empty() => (HostSelection::NoSections, None),
        None => {
            let mut configured: Vec<String> = hosts.iter().map(|h| h.name.to_owned()).collect();
            configured.sort_unstable();
            (HostSelection::Unmatched { configured }, None)
        }
    };
    let path_key = |key: &str, default: &str| -> Result<PathBuf, DevError> {
        match host_table.and_then(|h| h.get(key)) {
            None => Ok(root.join(default)),
            Some(toml::Value::String(s)) => Ok(root.join(s)),
            Some(_) => Err(config(format!(
                "host '{hostname}' {key} must be a path string"
            ))),
        }
    };
    let data_dir = path_key("data", DEFAULT_DATA)?;
    let scratch_dir = path_key("scratch", DEFAULT_SCRATCH)?;
    let output_dir = path_key("output", DEFAULT_OUTPUT)?;
    let host = host_table.cloned().unwrap_or_default();
    Ok(Paths {
        root,
        hostname,
        selection,
        data_dir,
        scratch_dir,
        output_dir,
        host,
    })
}

fn find_project_file() -> Result<PathBuf, DevError> {
    let cwd = std::env::current_dir().map_err(|e| config(format!("working directory: {e}")))?;
    let here = cwd.join("brokkr.toml");
    if here.is_file() {
        return Ok(here);
    }
    if let Some(parent) = cwd.parent() {
        let up = parent.join("brokkr.toml");
        if up.is_file() {
            return Ok(up);
        }
    }
    Err(config(format!(
        "no brokkr.toml in {} or its parent",
        cwd.display()
    )))
}

fn visit(
    path: &Path,
    stack: &mut Vec<PathBuf>,
    seen: &mut BTreeSet<PathBuf>,
    merged: &mut toml::Table,
) -> Result<(), DevError> {
    let at = |m: String| config(format!("{}: {m}", path.display()));
    let canonical = std::fs::canonicalize(path).map_err(|e| at(e.to_string()))?;
    if stack.contains(&canonical) {
        return Err(at("include cycle".into()));
    }
    if !seen.insert(canonical.clone()) {
        return Err(at("included more than once".into()));
    }
    let text = std::fs::read_to_string(&canonical).map_err(|e| at(e.to_string()))?;
    let mut table: toml::Table = toml::from_str(&text).map_err(|e| at(e.to_string()))?;
    let includes = match table.remove("include") {
        None => Vec::new(),
        Some(toml::Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                toml::Value::String(s) if !s.trim().is_empty() => Ok(s),
                _ => Err(at("'include' entries must be non-empty path strings".into())),
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(at("'include' must be an array of paths".into())),
    };
    let parent = canonical
        .parent()
        .ok_or_else(|| at("config has no parent".into()))?
        .to_owned();
    stack.push(canonical);
    for name in includes {
        visit(&parent.join(name), stack, seen, merged)?;
    }
    stack.pop();
    merge(merged, table);
    Ok(())
}

fn merge(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}
