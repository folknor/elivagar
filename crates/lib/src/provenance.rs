//! Provenance recorded in PMTiles archive metadata under the `elivagar` key.
//!
//! Groups are split by how a consumer must treat them, and the split is the
//! load-bearing part of the design:
//!
//! - `input` and `config` are the COMPARABILITY CONTRACT. Two archives whose
//!   contract differs describe different work, so a geometry diff between them
//!   carries no information about the code. A consumer compares these first
//!   and refuses the diff on mismatch. The motivating case: a raw PBF and a
//!   locations-prepass PBF drive different coordinate, membership and pin
//!   paths and produce legitimately different tiles, which reads as a large
//!   elivagar regression when the inputs are not recorded.
//! - `effective` and `build` are DIAGNOSTIC and must never be equality-gated.
//!   Given identical input and config they are a function of the code, and
//!   regression testing exists to compare revisions - gating them would refuse
//!   exactly the comparisons the gate is for. They explain a diff once the
//!   contract matches.
//!
//! Reproducibility constraint: nothing in this block may vary between two
//! builds of the same commit on the same input. No wall-clock, no hostname,
//! no absolute paths, no thread counts, no timings, no measured durations.
//! Same-commit builds are byte-identical and the corpus digest is recomputed
//! from archive content; a per-run value here would break both.
//!
//! The `ocean_artifact` member stays a separate top-level key rather than
//! moving under `elivagar`: `ocean::OceanArtifactKey::from_json` reads it at
//! the top level to validate the durable world-ocean artifact, and relocating
//! it would invalidate every artifact already built.

use crate::TilegenConfig;
use crate::ocean::Xxh128;
use crate::shortbread::Layer;
use pbfhogg::read::input::{InputFile, PinnedInput};
use serde_json::Value;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Schema version of the `elivagar` metadata member.
///
/// Bump when the meaning of an existing field changes. Adding a member does
/// not require a bump: readers ignore members they do not know, and the
/// contract comparison is defined over named fields, not over the whole
/// object.
pub const SCHEMA_VERSION: u32 = 1;

/// The archive contract consumed by the corpus gate. `input` and `config`
/// establish comparability. Build provenance is optional and diagnostic; it
/// is never part of equality gating.
#[derive(Debug, Clone)]
pub struct ContractDoc {
    pub input: Value,
    pub config: Value,
    /// Diagnostic build provenance, or `Value::Null` when absent.
    pub build: Value,
}

#[derive(Debug, Clone)]
pub enum ContractState {
    Contract(ContractDoc),
    Absent,
    Unavailable(String),
    Invalid,
    UnknownSchema(u64),
    Incomplete(&'static str),
}

pub fn extract_contract(metadata_json: &str) -> ContractState {
    let metadata: Value = match serde_json::from_str(metadata_json) {
        Ok(value) => value,
        Err(_) => return ContractState::Invalid,
    };
    extract_contract_from_value(&metadata)
}

pub(crate) fn extract_contract_from_value(metadata: &Value) -> ContractState {
    let Some(elivagar) = metadata.get("elivagar") else {
        return ContractState::Absent;
    };
    let Some(object) = elivagar.as_object() else {
        return ContractState::Invalid;
    };
    let Some(schema) = object.get("schema").and_then(Value::as_u64) else {
        return ContractState::Incomplete("schema");
    };
    if schema != u64::from(SCHEMA_VERSION) {
        return ContractState::UnknownSchema(schema);
    }
    let Some(input) = object.get("input") else {
        return ContractState::Incomplete("input");
    };
    let Some(config) = object.get("config") else {
        return ContractState::Incomplete("config");
    };
    ContractState::Contract(ContractDoc {
        input: input.clone(),
        config: config.clone(),
        build: object.get("build").cloned().unwrap_or(Value::Null),
    })
}

/// PBF header features observed on the input.
///
/// These are read from the header, not inferred from a filename, and they are
/// what actually determines which paths the pipeline takes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct PbfFeatures {
    /// `Sort.Type_then_ID` - enables the compact node store.
    pub sort_type_then_id: bool,
    /// `LocationsOnWays` - way elements carry inline node coordinates.
    pub locations_on_ways: bool,
    /// `WayMembers-v1` - injected relation membership, skips the relation scan.
    pub way_members_v1: bool,
    /// `SharedNodePins-v1` - injected global shared-node pins.
    pub shared_node_pins_v1: bool,
}

/// Stable provenance names for the paths selected from PBF header facts.
/// These same enums encode and decode checkpoint values, so their serde
/// renames are part of both wire formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CoordinateSource {
    #[serde(rename = "inline")]
    Inline,
    #[serde(rename = "node_store")]
    NodeStore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MembershipSource {
    #[serde(rename = "injected_v1")]
    InjectedV1,
    #[serde(rename = "relation_scan")]
    RelationScan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PinScope {
    #[serde(rename = "injected_v1")]
    InjectedV1,
    #[serde(rename = "block_local")]
    BlockLocal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ActiveLowZoomSource {
    #[serde(rename = "simplified")]
    Simplified,
    #[serde(rename = "full")]
    Full,
}

/// The serde representation shared by checkpoint and provenance. The
/// checkpoint also records this identity so a resume cannot reuse chunks from
/// a different ocean source.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum OceanContractKind {
    None,
    Shapefile {
        low_zoom_source: ActiveLowZoomSource,
        source_key: Value,
    },
    Artifact {
        low_zoom_source: ActiveLowZoomSource,
        artifact_key: Value,
    },
}

/// Content digest and byte length of the input PBF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct InputIdentity {
    pub xxh3_128: Xxh128,
    pub bytes: u64,
}

/// Identity of the input PBF.
///
/// `xxh3_128` is the identity. `name` is a label recorded for humans and must
/// never be used to decide comparability: two files named for the same region
/// and the same commit can be entirely different contracts, which is precisely
/// how a raw-vs-locations comparison gets mistaken for a code regression.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Input {
    /// File name only, never a path - an absolute path would be machine
    /// dependent and break same-input reproducibility across hosts.
    pub name: String,
    #[serde(flatten)]
    pub identity: InputIdentity,
    /// Replication timestamp from the PBF header, seconds since epoch. This
    /// describes the OSM snapshot, not the run, so it is reproducible.
    pub replication_timestamp: Option<i64>,
    pub features: PbfFeatures,
}

/// Ocean inputs as resolved for this run.
///
/// `mode` is part of the contract because the artifact path and the computed
/// shapefile path produce benignly different tiles for the same extract (see
/// the extract-consumption note in `pipeline/mod.rs`): descent seams depend on
/// each piece's clip extent. Comparing an artifact-active archive against an
/// artifact-absent one is therefore a contract mismatch, not a regression.
#[derive(Debug, Clone)]
pub struct OceanContract {
    /// Resolved producer mode with its source identity and low-zoom selection.
    pub kind: OceanContractKind,
    /// Whether the runtime pyramid simplifier ran.
    pub runtime_simplification: bool,
}

/// The archive form differs from the checkpoint's tagged `OceanContractKind`
/// and does not round-trip into it: it always carries `artifact_key` (null
/// outside artifact mode), names the none mode's low-zoom source `"none"`,
/// carries `source_key` only in computed mode, and adds
/// `runtime_simplification`. Those rules predate the tagged kind and are
/// pinned by committed corpus contracts, so they are spelled out here rather
/// than derived.
impl serde::Serialize for OceanContract {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        match &self.kind {
            OceanContractKind::None => {
                map.serialize_entry("mode", "none")?;
                map.serialize_entry("low_zoom_source", "none")?;
                map.serialize_entry("artifact_key", &Value::Null)?;
            }
            OceanContractKind::Shapefile {
                low_zoom_source,
                source_key,
            } => {
                map.serialize_entry("mode", "shapefile")?;
                map.serialize_entry("low_zoom_source", low_zoom_source)?;
                map.serialize_entry("source_key", source_key)?;
                map.serialize_entry("artifact_key", &Value::Null)?;
            }
            OceanContractKind::Artifact {
                low_zoom_source,
                artifact_key,
            } => {
                map.serialize_entry("mode", "artifact")?;
                map.serialize_entry("low_zoom_source", low_zoom_source)?;
                map.serialize_entry("artifact_key", artifact_key)?;
            }
        }
        map.serialize_entry("runtime_simplification", &self.runtime_simplification)?;
        map.end()
    }
}

/// What the run actually did, as opposed to what it was asked to do.
///
/// Diagnostic only, and deliberately outside the contract: given identical
/// `input` and `config` these are a pure function of the code, so gating on
/// them would refuse comparisons across revisions - exactly the comparisons a
/// regression gate exists to make. Change the path-selection logic and a
/// contract-gated consumer would refuse the diff precisely when it matters.
/// They are what explains a diff once the contract matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Effective {
    /// Inline way coordinates or a node-store lookup.
    pub coordinate_source: CoordinateSource,
    /// Injected membership or the relation-scan fallback.
    pub way_members: MembershipSource,
    /// Injected shared-node pins or the block-local fallback.
    pub shared_node_pins: PinScope,
}

/// One repository in the build closure.
///
/// `dirty` is decisive for how much the commit is worth: a dirty tree means
/// the commit names the nearest ancestor of the code that ran, not the code
/// that ran. Recording the pair keeps that distinction visible instead of
/// letting a hash imply an identity it does not have. Either field may be
/// unknown when git could not be consulted at build time (`commit` is then
/// the string `unknown`, `dirty` is null) - honest, and the only alternative
/// to guessing.
///
/// `source_xxh3_128` is a content digest of the source that was compiled
/// (`build/source_identity.rs` states the recipe), so two dirty builds of one
/// commit are told apart where `commit` plus `dirty: true` cannot. It is null
/// when the source could not be read. Added after 0.2.0, whose reader takes
/// `build` as opaque JSON, so archives carrying it stay readable there.
#[derive(Debug, serde::Serialize)]
struct Repo {
    commit: &'static str,
    dirty: Option<bool>,
    source_xxh3_128: Option<&'static str>,
}

/// A registry dependency, identified by its locked semver or `unknown`.
#[derive(Debug, serde::Serialize)]
struct Reader {
    version: &'static str,
}

/// The code closure that produced the archive.
///
/// Reported, never equality-gated: comparing two archives built from
/// different revisions is the entire point of a regression gate, so a
/// consumer that refused on a build mismatch would refuse every real
/// comparison.
///
/// pbfhogg moved from a path dependency to a pinned registry dependency, so it
/// no longer has a git tree and carries no commit/dirty pair - only its locked
/// semver, which `cargo_lock_xxh3_128` pins exactly but as an opaque checksum a
/// reader cannot resolve to a version. protohoggr appears only through that
/// checksum for the same reason and needs no field of its own. elivagar remains
/// the one git tree here, so only elivagar carries a commit/dirty pair.
///
/// `build.rs` writes the values as the typed initializer of [`BUILD`], so the
/// build script is the one place they are established and nothing here parses
/// them back out of strings.
#[derive(Debug, serde::Serialize)]
struct Build {
    elivagar: Repo,
    pbfhogg_reader: Reader,
    cargo_lock_xxh3_128: &'static str,
    cargo_features: &'static [&'static str],
}

const BUILD: Build = include!(concat!(env!("OUT_DIR"), "/build_closure.rs"));

/// Fanout caps keyed by layer name, omitting unsupported and uncapped layers.
///
/// Layer arrays are indexed by `Layer` discriminant; emitting names rather
/// than positions keeps the metadata readable and survives a reordering of
/// the enum, which a positional array would silently misattribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FanoutCaps([Option<std::num::NonZeroU32>; Layer::count()]);

impl serde::Serialize for FanoutCaps {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        for layer in Layer::ALL {
            if !layer.supports_fanout_cap() {
                continue;
            }
            if let Some(cap) = self.0[layer as usize] {
                map.serialize_entry(layer.name(), &cap.get())?;
            }
        }
        map.end()
    }
}

/// The `config` half of the comparability contract.
///
/// Built only by [`ContractConfig::new`], which destructures the whole
/// `TilegenConfig` with no rest pattern: a field added there is a compile
/// error here until it is classified, in this struct or out of it with a
/// reason. Before that, a new setting silently defaulted to "not in the
/// contract", which is the dangerous default - two archives differing in it
/// would pass the corpus gate's contract check.
///
/// The producer subset is embedded rather than listed again, so what a resume
/// must match is a subset of the archive contract by construction.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ContractConfig {
    #[serde(flatten)]
    pub(crate) producer: ProducerConfig,
    pub(crate) tile: crate::pipeline::TileContract,
    pub(crate) ocean: OceanContract,
}

impl ContractConfig {
    pub(crate) fn with_ocean(mut self, ocean: OceanContract) -> Self {
        self.ocean = ocean;
        self
    }

    pub(crate) fn new(config: &TilegenConfig, ocean: OceanContract) -> Self {
        let TilegenConfig {
            // Producer settings: see `ProducerConfig`.
            profile: _,
            min_zoom: _,
            max_zoom: _,
            fanout_caps: crate::FanoutCaps { values: _ },
            polygon_simplify_factor: crate::SimplifyFactor { value: _ },
            // Encoding. In through `TileContract`, which drops what a format
            // does not use (MLT records no gzip level). The level is gated
            // although the corpus digest is over decoded content, so a level
            // change refuses a comparison whose content is equal. That is
            // deliberate strictness: the contract names the encoding the
            // archive was built under, and a level change rotates the
            // baseline explicitly rather than passing as a no-op.
            tile_format: _,
            tile_compression: _,
            compression_level: _,
            // Ocean inputs. In through the resolved `OceanContract` (mode,
            // low-zoom source and the content key of the named inputs), never
            // through paths, which are machine dependent.
            ocean: ocean_inputs,
            // Out: the input PBF is identified by `Input` (content hash and
            // header features), not by where it lives; output and scratch
            // locations do not change content.
            pbf_path: _,
            output_path: _,
            tmp_dir: _,
            // Out: resume point, recorded diagnostically as
            // `execution.resumed_from`.
            skip_to: _,
            // Out: resources and storage strategy. None of these can change
            // what a consumer decodes from any tile; thread counts would also
            // break same-commit reproducibility.
            in_memory: _,
            threads: _,
            way_inflight_budget: _,
            dedup_cap: _,
            sort_chunk_size: _,
            compress_sort_chunks: _,
            // Out: node-store selection. The paths actually taken are recorded
            // diagnostically in `effective`; the input facts that decide them
            // are the header features in `input`. `locations_on_ways` only
            // asserts the header flag.
            force_sorted: _,
            allow_unsafe_flat_index: _,
            locations_on_ways: _,
        } = config;
        match ocean_inputs {
            Some(crate::OceanInputs {
                full: _,
                simplified: _,
                artifact: _,
            })
            | None => {}
        }
        Self {
            producer: ProducerConfig::new(config),
            tile: crate::pipeline::TileContract::from_fields(
                config.tile_format,
                config.tile_compression,
                config.compression_level,
            ),
            ocean,
        }
    }
}

/// The config that determines what phase12 writes into sort chunks.
///
/// Serialized flattened into the archive's `config`, and on its own into the
/// checkpoint, so both carry the same field names and values.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ProducerConfig {
    /// The Shortbread version decides what every matcher emits, so chunks
    /// built under one cannot be assembled under the other.
    profile: crate::shortbread::Profile,
    min_zoom: u8,
    max_zoom: u8,
    fanout_caps: FanoutCaps,
    polygon_simplify_factor: f64,
}

impl ProducerConfig {
    pub(crate) fn fanout_caps(&self) -> &[Option<std::num::NonZeroU32>; Layer::count()] {
        &self.fanout_caps.0
    }

    pub(crate) fn profile(&self) -> crate::shortbread::Profile {
        self.profile
    }

    pub(crate) fn simplify_factor(&self) -> f64 {
        self.polygon_simplify_factor
    }

    pub(crate) fn json(&self) -> Value {
        serde_json::to_value(self).expect("producer config is JSON serializable")
    }

    fn new(config: &TilegenConfig) -> Self {
        Self {
            profile: config.profile,
            min_zoom: config.min_zoom,
            max_zoom: config.max_zoom,
            fanout_caps: FanoutCaps(*config.fanout_caps.as_array()),
            polygon_simplify_factor: config.polygon_simplify_factor.get(),
        }
    }
}

/// The producer config as checkpoint JSON.
///
/// This is the subset a `--skip-to` run may NOT change, because the chunks on
/// disk were produced under it and cannot be reinterpreted: the profile decides
/// every match, zoom range decides
/// which zooms have records at all, fanout caps drop features per zoom, and the
/// simplify factor decides which vertices survive.
/// Resuming with any of these altered silently mixes two configs into one
/// archive and then records only the second.
///
/// Deliberately excludes the assemble-side settings - tile format, tile
/// compression, compression level, every memory budget, and the dedup cap.
/// Those are applied after the chunks are read, so a resumed run may
/// legitimately change them, and including them would reject safe resumes.
///
/// Compared as JSON rather than as a struct so the float factor needs no
/// float-equality dance, and so a mismatch can name the field that differs.
///
/// This is the resume-compatibility subset only, not the archive
/// comparability contract (`config` in the `elivagar` member, which adds
/// tile encoding and ocean). Equal values here do not make two
/// archives comparable. Public, and typed on the public request, because a
/// caller preparing a resume (the CLI integration tests forge checkpoints
/// with it) must compute exactly what the pipeline will check.
pub fn producer_config(config: &TilegenConfig) -> Value {
    serde_json::to_value(ProducerConfig::new(config)).expect("producer config is JSON serializable")
}

/// Name the producer-config fields that differ, for a resume error.
pub(crate) fn producer_config_diff(checkpoint: &Value, current: &Value) -> Vec<String> {
    let mut diffs = Vec::new();
    let mut seen = rustc_hash::FxHashSet::default();
    let empty = serde_json::Map::new();
    let a = checkpoint.as_object().unwrap_or(&empty);
    let b = current.as_object().unwrap_or(&empty);
    for key in a.keys().chain(b.keys()) {
        let (was, now) = (a.get(key), b.get(key));
        if was != now && seen.insert(key.as_str()) {
            diffs.push(format!(
                "{key} (chunks: {}, this run: {})",
                was.unwrap_or(&Value::Null),
                now.unwrap_or(&Value::Null)
            ));
        }
    }
    diffs
}

/// Build the `elivagar` metadata value from a run's resolved contract.
///
/// Crate-private: the member describes a run that happened, so it is built
/// only by the pipeline from its resolved plan. A public form taking a
/// `TilegenConfig` was removed; it had no caller, and composing a contract
/// from a request outside a run would record a config no tiles were made
/// under.
///
/// `effective` is omitted when the caller cannot supply the path choices that
/// produced the tiles. They are not guessed from current config, which would
/// describe what this invocation *would* have done instead.
///
/// `resumed_from` names the phase a resumed run started at, and is null for
/// a full run.
pub(crate) fn build_resolved(
    input: &Input,
    config: ContractConfig,
    effective: Option<Effective>,
    resumed_from: Option<crate::pipeline::SkipTo>,
) -> Value {
    let provenance = Provenance {
        schema: SCHEMA_VERSION,
        input,
        config,
        build: &BUILD,
        execution: Execution { resumed_from },
        effective,
    };
    // Through `Value`, not straight into the metadata document: `Value`
    // objects are sorted maps, and that ordering - not struct field order - is
    // what the committed corpus contracts and same-commit byte identity rely
    // on.
    serde_json::to_value(&provenance).expect("provenance is JSON serializable")
}

/// The whole `elivagar` member as written. Typed on the write side only.
///
/// The read side stays `serde_json::Value` (`ContractDoc`) on purpose. The
/// gating policy - which fields refuse, which only warn - belongs to the
/// consumer that gates (brokkr), and what it needs from this crate is the
/// evidence unnormalized: a typed decode would drop members this build does
/// not know, collapse missing versus null, or supply defaults, and each of
/// those can hide a contract difference between two archives. `inspect`
/// likewise degrades field by field ("unknown - block declares no X") where a
/// derived decode would fail the whole block. For the same reason this crate
/// exports no `gated_eq`-style comparison of its own.
#[derive(serde::Serialize)]
struct Provenance<'a> {
    schema: u32,
    input: &'a Input,
    config: ContractConfig,
    build: &'a Build,
    execution: Execution,
    #[serde(skip_serializing_if = "Option::is_none")]
    effective: Option<Effective>,
}

#[derive(serde::Serialize)]
struct Execution {
    resumed_from: Option<crate::pipeline::SkipTo>,
}

/// XXH3-128 of a file, lowercase hex, with its byte length.
///
/// Streamed through a fixed buffer rather than hashed over an mmap of the
/// whole file: this runs concurrently with phase12 on a full run (see
/// [`BackgroundHash`]), and a whole-file mapping would let file-backed pages
/// count into the process RSS the sidecar samples - a planet-sized input
/// would read as a planet-sized RSS spike in the phase whose memory the
/// 30 GB ledger watches most closely. Buffered reads populate the same page
/// cache without ever holding more than one buffer resident.
pub fn hash_file(path: &Path) -> io::Result<InputIdentity> {
    hash_reader(File::open(path)?)
}

pub(crate) fn hash_input(pin: &PinnedInput) -> io::Result<InputIdentity> {
    let input = InputFile::open(pin)?;
    let end = input.size()?;
    hash_reader(PositionalReader { input, pos: 0, end })
}

/// A `Read` over a pinned input through its positional reads, up to the size
/// the open description reported. pbfhogg exposes no descriptor, so this is
/// how the pin's own file is streamed.
struct PositionalReader {
    input: InputFile,
    pos: u64,
    end: u64,
}

impl Read for PositionalReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.end - self.pos;
        let n = usize::try_from(remaining).map_or(buf.len(), |r| r.min(buf.len()));
        if n == 0 {
            return Ok(0);
        }
        self.input.read_exact_at(&mut buf[..n], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

fn hash_reader(mut reader: impl Read) -> io::Result<InputIdentity> {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    let mut buffer = vec![0_u8; 8 << 20];
    let mut bytes = 0_u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        let read = u64::try_from(read)
            .map_err(|_| io::Error::other("read size does not fit a u64 byte count"))?;
        bytes = bytes
            .checked_add(read)
            .ok_or_else(|| io::Error::other("file length exceeds the u64 byte count"))?;
    }
    Ok(InputIdentity {
        xxh3_128: Xxh128::from_u128(hasher.digest128()),
        bytes,
    })
}

/// The input-PBF identity hash running on its own thread, overlapped with the
/// phase that reads the same file.
///
/// Identifying the input means reading all of it, and doing that serially is
/// real wall: measured at ~15s on the 19 GB north-america input (the
/// PHASE12_END-to-OCEAN_START gap, 2026-07-15), because by the time phase12
/// has streamed the file its head is long evicted from page cache. Run
/// concurrently the hash hides behind phase12, which processes the same bytes
/// one to two orders of magnitude slower than the hash reads them; the
/// hasher's readahead also warms the cache ahead of the pipeline reader.
pub struct BackgroundHash {
    handle: std::thread::JoinHandle<io::Result<InputIdentity>>,
}

impl BackgroundHash {
    /// Start hashing `path` on a named background thread.
    pub fn spawn(path: std::path::PathBuf) -> Self {
        Self::spawn_job(move || hash_file(&path))
    }

    pub(crate) fn spawn_pinned(pin: &PinnedInput) -> Self {
        let pin = pin.clone();
        Self::spawn_job(move || hash_input(&pin))
    }

    fn spawn_job(job: impl FnOnce() -> io::Result<InputIdentity> + Send + 'static) -> Self {
        let handle = std::thread::Builder::new()
            .name("input-hash".to_string())
            .spawn(job)
            .expect("spawning the input-hash thread");
        Self { handle }
    }

    /// Block until the hash is done and return it. Any residual wait here is
    /// the caller's to instrument; a panic on the hasher thread propagates as
    /// an I/O-shaped error rather than being swallowed.
    pub fn join(self) -> io::Result<InputIdentity> {
        self.handle.join().map_err(|_| {
            io::Error::other("input-hash thread panicked while hashing the input PBF")
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The production boundary: every member reaches the archive through
    /// `serde_json::to_value`.
    fn json_of<T: serde::Serialize>(value: &T) -> Value {
        serde_json::to_value(value).expect("serializable")
    }

    #[test]
    fn input_keeps_its_established_wire_bytes() {
        assert_eq!(
            json_of(&input()).to_string(),
            r#"{"bytes":531544047,"features":{"locations_on_ways":true,"shared_node_pins_v1":true,"sort_type_then_id":true,"way_members_v1":true},"name":"denmark-locations-prepass.osm.pbf","replication_timestamp":1771622445,"xxh3_128":"58c47f32d3a55b04a56813565efc78ac"}"#,
        );
        let undated = Input {
            replication_timestamp: None,
            ..input()
        };
        assert_eq!(json_of(&undated)["replication_timestamp"], Value::Null);
    }

    #[test]
    fn build_keeps_its_established_wire_bytes() {
        let build = |dirty, cargo_features| Build {
            elivagar: Repo {
                commit: "9d7e56a",
                dirty,
                source_xxh3_128: Some("00112233445566778899aabbccddeeff"),
            },
            pbfhogg_reader: Reader { version: "0.5.0" },
            cargo_lock_xxh3_128: "0fed0b9a",
            cargo_features,
        };
        assert_eq!(
            json_of(&build(Some(true), &["default", "mlt"])).to_string(),
            r#"{"cargo_features":["default","mlt"],"cargo_lock_xxh3_128":"0fed0b9a","elivagar":{"commit":"9d7e56a","dirty":true,"source_xxh3_128":"00112233445566778899aabbccddeeff"},"pbfhogg_reader":{"version":"0.5.0"}}"#,
        );
        assert_eq!(
            json_of(&build(Some(false), &[]))["elivagar"]["dirty"],
            json!(false)
        );
        assert_eq!(
            json_of(&build(Some(false), &[]))["cargo_features"],
            json!([])
        );
        assert_eq!(json_of(&build(None, &[]))["elivagar"]["dirty"], Value::Null);
        // The generated closure itself takes the same shape.
        let real = json_of(&BUILD);
        assert!(real["elivagar"]["commit"].is_string());
        let source = &real["elivagar"]["source_xxh3_128"];
        assert!(
            source.is_null()
                || source.as_str().is_some_and(
                    |hex| hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                ),
            "source digest is 32 hex digits or null: {source}"
        );
        assert!(real["cargo_features"].is_array());
    }

    #[test]
    fn shapefile_ocean_contract_carries_source_key_and_null_artifact_key() {
        let ocean = OceanContract {
            kind: OceanContractKind::Shapefile {
                low_zoom_source: ActiveLowZoomSource::Full,
                source_key: json!({"k": 1}),
            },
            runtime_simplification: false,
        };
        assert_eq!(
            json_of(&ocean).to_string(),
            r#"{"artifact_key":null,"low_zoom_source":"full","mode":"shapefile","runtime_simplification":false,"source_key":{"k":1}}"#,
        );
    }

    #[test]
    fn producer_config_is_flattened_into_the_contract_config() {
        let config = ContractConfig {
            producer: ProducerConfig {
                profile: crate::shortbread::Profile::Shortbread1_1,
                min_zoom: 2,
                max_zoom: 13,
                fanout_caps: FanoutCaps([None; Layer::count()]),
                polygon_simplify_factor: 1.5,
            },
            tile: crate::pipeline::TileContract::Mlt,
            ocean: OceanContract {
                kind: OceanContractKind::None,
                runtime_simplification: true,
            },
        };
        let value = json_of(&config);
        assert_eq!(
            value.to_string(),
            r#"{"fanout_caps":{},"max_zoom":13,"min_zoom":2,"ocean":{"artifact_key":null,"low_zoom_source":"none","mode":"none","runtime_simplification":true},"polygon_simplify_factor":1.5,"profile":"shortbread-1.1","tile":{"compression":"none","format":"mlt"}}"#,
        );
        let producer = json_of(&config.producer);
        for (key, field) in producer.as_object().expect("object") {
            assert_eq!(&value[key], field, "producer field {key} must match");
        }
    }

    fn features() -> PbfFeatures {
        PbfFeatures {
            sort_type_then_id: true,
            locations_on_ways: true,
            way_members_v1: true,
            shared_node_pins_v1: true,
        }
    }

    fn input() -> Input {
        Input {
            name: "denmark-locations-prepass.osm.pbf".to_string(),
            identity: InputIdentity {
                xxh3_128: "58c47f32d3a55b04a56813565efc78ac"
                    .parse()
                    .expect("valid XXH3-128"),
                bytes: 531_544_047,
            },
            replication_timestamp: Some(1_771_622_445),
            features: features(),
        }
    }

    #[test]
    fn input_records_hash_and_observed_features() {
        let value = json_of(&input());
        assert_eq!(value["xxh3_128"], "58c47f32d3a55b04a56813565efc78ac");
        assert_eq!(value["bytes"], 531_544_047_u64);
        assert_eq!(value["features"]["locations_on_ways"], true);
        assert_eq!(value["features"]["way_members_v1"], true);
        assert_eq!(value["features"]["shared_node_pins_v1"], true);
        assert_eq!(value["features"]["sort_type_then_id"], true);
    }

    #[test]
    fn raw_and_locations_inputs_differ_in_the_contract() {
        // The incident this schema exists to prevent: same region, same
        // commit, same everything a filename can express, but a different
        // contract. The two must not compare equal.
        let locations = json_of(&input());
        let mut raw_input = input();
        raw_input.name = "denmark-raw.osm.pbf".to_string();
        raw_input.identity.xxh3_128 = "aa5bb8650000000000000000deadbeef"
            .parse()
            .expect("valid XXH3-128");
        raw_input.features = PbfFeatures {
            sort_type_then_id: true,
            ..PbfFeatures::default()
        };
        let raw = json_of(&raw_input);
        assert_ne!(raw, locations);
        assert_ne!(raw["features"], locations["features"]);
        assert_ne!(raw["xxh3_128"], locations["xxh3_128"]);
    }

    #[test]
    fn typed_paths_and_resume_keep_their_wire_names() {
        for (effective, expected) in [
            (
                Effective {
                    coordinate_source: CoordinateSource::Inline,
                    way_members: MembershipSource::InjectedV1,
                    shared_node_pins: PinScope::InjectedV1,
                },
                r#"{"coordinate_source":"inline","shared_node_pins":"injected_v1","way_members":"injected_v1"}"#,
            ),
            (
                Effective {
                    coordinate_source: CoordinateSource::NodeStore,
                    way_members: MembershipSource::RelationScan,
                    shared_node_pins: PinScope::BlockLocal,
                },
                r#"{"coordinate_source":"node_store","shared_node_pins":"block_local","way_members":"relation_scan"}"#,
            ),
        ] {
            let value = json_of(&effective);
            assert_eq!(value.to_string(), expected);
            assert_eq!(
                serde_json::from_value::<Effective>(value).expect("typed paths"),
                effective,
            );
        }
        for (phase, expected) in [
            (None, "null"),
            (Some(crate::pipeline::SkipTo::Ocean), "\"ocean\""),
            (Some(crate::pipeline::SkipTo::Sort), "\"sort\""),
            (Some(crate::pipeline::SkipTo::Assemble), "\"assemble\""),
        ] {
            assert_eq!(
                serde_json::to_string(&phase).expect("resume phase"),
                expected
            );
        }
    }

    #[test]
    fn no_ocean_contract_keeps_null_key_and_omits_source_key() {
        let ocean = OceanContract {
            kind: OceanContractKind::None,
            runtime_simplification: true,
        };
        assert_eq!(
            json_of(&ocean).to_string(),
            r#"{"artifact_key":null,"low_zoom_source":"none","mode":"none","runtime_simplification":true}"#,
        );
    }

    #[test]
    fn artifact_contract_keeps_the_flat_json_shape() {
        // Keep the established wire schema local: corpus/ is excluded from
        // the published crate, whose unit tests must still compile.
        let mut expected = json!({
            "mode": "artifact",
            "runtime_simplification": true,
            "low_zoom_source": "simplified",
            "artifact_key": {
                "full_shp_xxh128": "c10be1c7843cf9e59bed0a44c1e232e7",
                "full_shx_xxh128": "c65e7ee5a2027b4e488f741119218a71",
                "simplified_shp_xxh128": "b3417e31c2873dcfd106aa2e7d5e3b2a",
                "simplified_shx_xxh128": "55c4a5d3476116d7b800122a074ba70b",
                "min_zoom": 0,
                "max_zoom": 14,
                "compression_level": 6,
                "policy_version": crate::ocean::OCEAN_POLICY_VERSION,
            },
        });
        let mut key = crate::ocean::OceanArtifactKey::from_json(&expected["artifact_key"])
            .expect("valid artifact key");
        let ocean = OceanContract {
            kind: OceanContractKind::Artifact {
                low_zoom_source: ActiveLowZoomSource::Simplified,
                artifact_key: key.to_json(),
            },
            runtime_simplification: true,
        };
        assert_eq!(
            serde_json::to_string(&json_of(&ocean)).expect("serialized ocean contract"),
            serde_json::to_string(&expected).expect("serialized committed ocean contract"),
        );

        key.source.simplified_shp_xxh128 = None;
        key.source.simplified_shx_xxh128 = None;
        expected["artifact_key"]["simplified_shp_xxh128"] = Value::Null;
        expected["artifact_key"]["simplified_shx_xxh128"] = Value::Null;
        let ocean = OceanContract {
            kind: OceanContractKind::Artifact {
                low_zoom_source: ActiveLowZoomSource::Simplified,
                artifact_key: key.to_json(),
            },
            ..ocean
        };
        assert_eq!(
            serde_json::to_string(&json_of(&ocean)).expect("serialized ocean contract"),
            serde_json::to_string(&expected).expect("serialized committed ocean contract"),
        );
    }

    #[test]
    fn fanout_cap_map_omits_defaults_and_unsupported_layers() {
        let mut caps = [None; Layer::count()];
        caps[Layer::Buildings as usize] = std::num::NonZeroU32::new(4096);
        caps[Layer::Ocean as usize] = std::num::NonZeroU32::new(2048);
        let value = json_of(&FanoutCaps(caps));
        let obj = value.as_object().expect("layer map must be an object");
        assert_eq!(
            obj.len(),
            1,
            "uncapped and unsupported layers must be omitted"
        );
        assert_eq!(
            serde_json::to_string(&value).expect("serializes"),
            r#"{"buildings":4096}"#
        );
        assert_eq!(value[Layer::Buildings.name()], 4096);
        assert!(value.get(Layer::Ocean.name()).is_none());
    }

    #[test]
    fn hash_file_matches_xxh3_of_contents() {
        let dir = crate::SCRATCH.dir(module_path!(), "hash_file_matches_xxh3_of_contents");
        let path = dir.as_path().join("input.bin");
        let bytes = b"elivagar provenance".to_vec();
        std::fs::write(&path, &bytes).expect("write");
        let identity = hash_file(&path).expect("hash");
        assert_eq!(identity.bytes, bytes.len() as u64);
        assert_eq!(
            identity.xxh3_128.to_string(),
            format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes))
        );
        assert_eq!(identity.xxh3_128.to_string().len(), 32);
    }

    #[test]
    fn hash_file_streams_across_buffer_boundaries() {
        // Content deliberately larger than one 8 MiB read and not a multiple
        // of it, so the streaming hasher crosses a buffer boundary and
        // finishes on a partial read. Must match the one-shot digest.
        let dir = crate::SCRATCH.dir(module_path!(), "hash_file_streams_across_buffer_boundaries");
        let path = dir.as_path().join("input.bin");
        let mut bytes = vec![0_u8; (8 << 20) + 4097];
        for (i, b) in bytes.iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            {
                *b = (i % 251) as u8;
            }
        }
        std::fs::write(&path, &bytes).expect("write");
        let identity = hash_file(&path).expect("hash");
        assert_eq!(identity.bytes, bytes.len() as u64);
        assert_eq!(
            identity.xxh3_128.to_string(),
            format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes))
        );
    }

    #[test]
    fn background_hash_matches_synchronous_hash() {
        let dir = crate::SCRATCH.dir(module_path!(), "background_hash_matches_synchronous_hash");
        let path = dir.as_path().join("input.bin");
        std::fs::write(&path, b"elivagar provenance").expect("write");
        let background = BackgroundHash::spawn(path.clone()).join().expect("join");
        let synchronous = hash_file(&path).expect("hash");
        assert_eq!(background, synchronous);
    }

    #[test]
    fn background_hash_join_reports_missing_file() {
        let err = BackgroundHash::spawn(std::path::PathBuf::from(
            "/nonexistent/elivagar-provenance-test.pbf",
        ))
        .join()
        .expect_err("missing file must error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    fn contract_metadata() -> String {
        json!({
            "elivagar": {
                "schema": SCHEMA_VERSION,
                "input": {"name": "denmark", "xxh3_128": "ab", "features": {"locations_on_ways": true}},
                "config": {"ocean": {"artifact_key": {"policy_version": 2}}, "fanout_cap": 8},
                "build": {"elivagar": {"commit": "abc", "dirty": false}}
            }
        })
        .to_string()
    }

    #[test]
    fn extract_contract_names_every_no_contract_case() {
        assert!(matches!(
            extract_contract("not json"),
            ContractState::Invalid
        ));
        assert!(matches!(extract_contract("{}"), ContractState::Absent));
        assert!(matches!(
            extract_contract(r#"{"elivagar": 7}"#),
            ContractState::Invalid
        ));
        assert!(matches!(
            extract_contract(r#"{"elivagar": {}}"#),
            ContractState::Incomplete("schema")
        ));
        assert!(matches!(
            extract_contract(r#"{"elivagar": {"schema": 999}}"#),
            ContractState::UnknownSchema(999)
        ));
        assert!(matches!(
            extract_contract(r#"{"elivagar": {"schema": 1, "config": {}, "build": {}}}"#),
            ContractState::Incomplete("input")
        ));
        assert!(matches!(
            extract_contract(&contract_metadata()),
            ContractState::Contract(_)
        ));
        let ContractState::Contract(contract) =
            extract_contract(r#"{"elivagar": {"schema": 1, "input": {}, "config": {}}}"#)
        else {
            panic!("missing diagnostic build must not make the contract incomplete");
        };
        assert_eq!(contract.build, Value::Null);
    }
}
