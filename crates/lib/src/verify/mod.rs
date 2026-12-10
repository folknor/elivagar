//! PMTiles output verification.
//!
//! Validates a PMTiles archive end-to-end: container integrity, metadata schema,
//! tile decompression, MVT payload structure, and layer coverage.
//!
//! This module is the coordinator: container checks, run traversal, the
//! per-class outcome cache, the error cap and the report. Each tile is parsed
//! once strictly (`tile`) and the checks read that parse as plain functions -
//! `geometry` and `paint_order` per layer, `ocean` per tile. They are not a
//! trait-object list on purpose: the set is fixed and always runs, nothing
//! selects among them at runtime, and their outputs differ in kind (first
//! error over an interleaved layer walk, every ring problem, a statistics
//! accumulator), so what they share is the ordering and cap policy here, not
//! an interface.

mod finding;
pub use finding::{Finding, GeometryLimitError, PaintOrderError, TileFinding};
use std::sync::Arc;
mod geometry;
mod ocean;
mod paint_order;
mod tile;

use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::Path;

use crate::archive::Archive;
use crate::shortbread::{AttrKey, Layer, Profile};
use crate::tiling::{ARCHIVE_MAX_ZOOM, TileId};
use geometry::MVT_EXTENT;
use tile::{CheckedLayer, parse_checked_tile};

/// One slot per archive zoom.
pub const ARCHIVE_ZOOM_COUNT: usize = ARCHIVE_MAX_ZOOM as usize + 1;

/// Coordinates of an id inside a directory run. `read_all_runs` refuses runs
/// reaching past the last addressable tile, so every such id is an address.
fn tile_coord(tile_id: u64) -> (u8, u32, u32) {
    TileId::new(tile_id)
        .expect("checked directory runs hold addressable ids")
        .coord()
}

/// Maximum number of retained tile diagnostics; traversal always completes.
const MAX_TILE_ERRORS: usize = 100;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ValidationClass {
    z: u8,
    seam: bool,
    extent: i64,
}

impl ValidationClass {
    fn for_tile(z: u8, x: u32) -> Self {
        let max_x = (1_u32 << z).saturating_sub(1);
        Self {
            z,
            seam: x == 0 || x == max_x,
            extent: MVT_EXTENT,
        }
    }
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum VerifyError {
    Io(io::Error),
    Decode(crate::DecodeError),
    Container(crate::DecodeError),
    Metadata(crate::DecodeError),
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VerifyError::Decode(e) => write!(f, "decode error: {e}"),
            VerifyError::Io(e) => write!(f, "I/O error: {e}"),
            VerifyError::Container(msg) => write!(f, "container error: {msg}"),
            VerifyError::Metadata(msg) => write!(f, "metadata error: {msg}"),
        }
    }
}

impl From<io::Error> for VerifyError {
    fn from(e: io::Error) -> Self {
        VerifyError::Io(e)
    }
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

pub struct VerifyReport {
    pub tiles_checked: u64,
    /// Number of distinct stored payloads in --unique-payloads mode.
    pub unique_blobs: u64,
    /// Number of PMTiles directory tile runs traversed.
    pub directory_runs: u64,
    /// Addressed tiles, grouped by archive zoom (0 through 31: verify reads
    /// any archive, not only profile-range ones), retained even when shared
    /// payloads are checked only once.
    pub addressed_per_zoom: [u64; ARCHIVE_ZOOM_COUNT],
    pub unique_payloads: bool,
    pub tile_errors: Vec<TileFinding>,
    /// Total findings, including diagnostics omitted by the presentation cap.
    pub tile_error_count: u64,
    /// BTreeSet, not a hash set: this is iterated to build the "undeclared
    /// layers" warning, so the report order must not depend on hash order.
    pub layers_observed: BTreeSet<String>,
    pub layers_declared: Vec<String>,
    pub passed: bool,
    pub geometry_stats: Option<GeometryStats>,
}

/// Per-zoom ocean-layer geometry statistics (--geometry-stats).
#[derive(Default)]
pub struct ZoomGeomStats {
    pub features: u64,
    pub rings: u64,
    /// Sum of encoded ocean layer protobuf bytes for tiles at this zoom.
    pub encoded_bytes: u64,
    /// One entry per ring: vertex count (closed ring, incl. closing vertex).
    pub ring_vertex_counts: Vec<u32>,
    /// Adjacent equal vertex pairs within rings (excludes ring closure).
    pub consecutive_dups: u64,
    /// Single-ring features whose ring is a 4-corner rectangle covering the
    /// full [0, 4096] extent (buffered full-tile ocean fills).
    pub full_tile_features: u64,
}

struct CachedTileOutcome {
    layer_names: Vec<String>,
    /// Every finding for the payload in report order: structure, then the
    /// first geometry or paint-order violation, then each ocean ring problem.
    findings: Vec<Arc<Finding>>,
    geometry_stats: Option<ZoomGeomStats>,
}

#[derive(Default)]
pub struct GeometryStats {
    pub per_zoom: std::collections::BTreeMap<u8, ZoomGeomStats>,
}

impl GeometryStats {
    /// Print a per-zoom table to stdout.
    pub fn print_summary(&self) {
        println!();
        println!("Ocean geometry stats:");
        println!(
            "{:>4}  {:>9}  {:>9}  {:>13}  {:>9}  {:>9}  {:>11}  {:>9}",
            "zoom",
            "features",
            "rings",
            "encoded_bytes",
            "max_verts",
            "p99_verts",
            "consec_dups",
            "full_tile"
        );
        for (z, s) in &self.per_zoom {
            let mut counts = s.ring_vertex_counts.clone();
            counts.sort_unstable();
            let max = counts.last().copied().unwrap_or(0);
            let p99 = if counts.is_empty() {
                0
            } else {
                counts[(counts.len() - 1).min(counts.len() * 99 / 100)]
            };
            println!(
                "{:>4}  {:>9}  {:>9}  {:>13}  {:>9}  {:>9}  {:>11}  {:>9}",
                z,
                s.features,
                s.rings,
                s.encoded_bytes,
                max,
                p99,
                s.consecutive_dups,
                s.full_tile_features
            );
        }
    }
}

impl VerifyReport {
    /// Print a human-readable summary to stdout.
    pub fn print_summary(&self) {
        if self.passed {
            println!("PASS  ({} tiles checked)", self.tiles_checked);
        } else {
            println!("FAIL  ({} tiles checked)", self.tiles_checked);
        }

        if self.unique_payloads {
            println!(
                "Unique payloads: {} blobs across {} directory runs",
                self.unique_blobs, self.directory_runs
            );
            for (z, addressed) in self.addressed_per_zoom.iter().enumerate() {
                if *addressed != 0 {
                    println!("  z{z}: {addressed} addressed tiles");
                }
            }
        }

        if !self.tile_errors.is_empty() {
            println!();
            println!("Tile errors ({}):", self.tile_error_count);
            for err in &self.tile_errors {
                println!("  {err}");
            }
            if self.tile_error_count > self.tile_errors.len() as u64 {
                println!("  ... (showing first {MAX_TILE_ERRORS} errors)");
            }
        }

        // Layer coverage summary.
        let shortbread_names: FxHashSet<&str> = Layer::ALL.iter().map(|l| l.name()).collect();

        let declared_set: FxHashSet<&str> =
            self.layers_declared.iter().map(String::as_str).collect();

        // Layers observed in tiles but not declared in metadata.
        let undeclared: Vec<&str> = self
            .layers_observed
            .iter()
            .filter(|l| !declared_set.contains(l.as_str()))
            .map(String::as_str)
            .collect();

        // Layers declared but never seen in any tile.
        let unseen: Vec<&str> = self
            .layers_declared
            .iter()
            .filter(|l| !self.layers_observed.contains(l.as_str()))
            .map(String::as_str)
            .collect();

        // Declared layer names that aren't valid Shortbread layer names.
        let non_shortbread: Vec<&str> = self
            .layers_declared
            .iter()
            .filter(|l| !shortbread_names.contains(l.as_str()))
            .map(String::as_str)
            .collect();

        if !undeclared.is_empty() {
            println!();
            println!(
                "Warning: layers observed in tiles but not declared in metadata: {undeclared:?}"
            );
        }
        if !unseen.is_empty() {
            println!();
            println!("Info: layers declared in metadata but not observed in any tile: {unseen:?}");
        }
        if !non_shortbread.is_empty() {
            println!();
            println!("Warning: declared layers not in Shortbread schema: {non_shortbread:?}");
        }

        println!();
        println!(
            "Layers: {} observed, {} declared",
            self.layers_observed.len(),
            self.layers_declared.len()
        );
    }
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

/// Verify a PMTiles archive. Returns a report on success, or a fatal error
/// if the container or metadata is unreadable.
pub fn verify(path: &Path) -> Result<VerifyReport, VerifyError> {
    verify_opts(path, false)
}

/// Verify with options: `geometry_stats` additionally collects per-zoom
/// ocean-layer geometry statistics into the report.
#[allow(clippy::too_many_lines)]
pub fn verify_opts(path: &Path, geometry_stats: bool) -> Result<VerifyReport, VerifyError> {
    verify_opts_unique(path, geometry_stats, false)
}

/// Verify with optional unique-payload traversal. The unique mode validates a
/// blob once per zoom and seam class while retaining addressed-tile accounting.
#[allow(clippy::too_many_lines)]
pub fn verify_opts_unique(
    path: &Path,
    geometry_stats: bool,
    unique_payloads: bool,
) -> Result<VerifyReport, VerifyError> {
    // -- Open and validate header --
    let reader = Archive::open(path)?;
    let header = *reader.header();

    reader.tile_decoder()?;

    // Zoom sanity.
    if header.min_zoom > header.max_zoom {
        return Err(VerifyError::Container(crate::DecodeError::malformed(
            "container",
            format!(
                "min_zoom ({}) > max_zoom ({})",
                header.min_zoom, header.max_zoom
            ),
        )));
    }

    // -- Section bounds --
    reader.check_layout()?;

    // Dedup invariant: unique <= addressed.
    if header.tile_contents > header.addressed_tiles {
        return Err(VerifyError::Container(crate::DecodeError::malformed(
            "container",
            format!(
                "num_unique ({}) > num_addressed ({})",
                header.tile_contents, header.addressed_tiles
            ),
        )));
    }

    // -- Metadata --
    let metadata_json = reader.metadata()?;
    let parsed: serde_json::Value = serde_json::from_str(&metadata_json)
        .map_err(|e| VerifyError::Metadata(crate::DecodeError::caused("metadata JSON", e)))?;

    let profile = recorded_profile(&parsed)?;
    let layers_declared = extract_declared_layers(&parsed, profile)?;

    // -- Tile traversal --
    let runs = reader.read_all_runs()?;

    let mut tiles_checked: u64 = 0;
    let mut tile_errors = Vec::new();
    let mut tile_error_count = 0_u64;
    let mut layers_observed: BTreeSet<String> = BTreeSet::new();
    let mut stats: Option<GeometryStats> = geometry_stats.then(GeometryStats::default);
    let mut seen_payloads: FxHashSet<(u64, u64, ValidationClass)> = FxHashSet::default();
    let mut unique_blobs: FxHashSet<(u64, u64)> = FxHashSet::default();
    let mut addressed_per_zoom = [0_u64; ARCHIVE_ZOOM_COUNT];

    for run in runs.as_slice() {
        let run_start = run.start().raw();
        let run_end = run.end();
        let blob = run.blob();
        let mut unique_tiles = Vec::new();
        for tile_id in run_start..run_end {
            let (z, x, y) = tile_coord(tile_id);
            addressed_per_zoom[usize::from(z)] += 1;
            if unique_payloads {
                let class = ValidationClass::for_tile(z, x);
                if seen_payloads.insert((blob.offset, blob.length, class)) {
                    unique_blobs.insert((blob.offset, blob.length));
                    unique_tiles.push((tile_id, z, x, y, class));
                }
            }
        }
        if unique_payloads && unique_tiles.is_empty() {
            continue;
        }

        // Every addressed tile in a run has the same blob. Read and decompress
        // it once, then retain per-tile report attribution below.
        let decompressed = match reader.read_tile(blob) {
            Ok(data) => data,
            Err(e) => {
                let finding = payload_finding(e)?;
                let error_tiles: Box<dyn Iterator<Item = (u64, u8, u32, u32)>> = if unique_payloads
                {
                    Box::new(
                        unique_tiles
                            .iter()
                            .map(|&(tile_id, z, x, y, _class)| (tile_id, z, x, y)),
                    )
                } else {
                    Box::new((run_start..run_end).map(|tile_id| {
                        let (z, x, y) = tile_coord(tile_id);
                        (tile_id, z, x, y)
                    }))
                };
                for (_tile_id, z, x, y) in error_tiles {
                    tile_error_count += 1;
                    if tile_errors.len() < MAX_TILE_ERRORS {
                        tile_errors.push(TileFinding {
                            z,
                            x,
                            y,
                            finding: Arc::clone(&finding),
                        });
                    }
                    tiles_checked += 1;
                }
                continue;
            }
        };

        // Cache the complete outcome per class within this run. Keeping the
        // cache run-local avoids retaining layer strings and ring statistics
        // for every distinct payload in a large archive.
        let mut payload_outcomes: FxHashMap<ValidationClass, CachedTileOutcome> =
            FxHashMap::default();
        let validation_tiles: Box<dyn Iterator<Item = (u64, u8, u32, u32, ValidationClass)>> =
            if unique_payloads {
                Box::new(unique_tiles.into_iter())
            } else {
                Box::new((run_start..run_end).map(|tile_id| {
                    let (z, x, y) = tile_coord(tile_id);
                    (tile_id, z, x, y, ValidationClass::for_tile(z, x))
                }))
            };
        for (_tile_id, z, x, y, class) in validation_tiles {
            let uncached_outcome = unique_payloads
                .then(|| build_tile_outcome(&decompressed, class, geometry_stats, profile));
            let outcome: &CachedTileOutcome = if let Some(outcome) = uncached_outcome.as_ref() {
                outcome
            } else {
                payload_outcomes.entry(class).or_insert_with(|| {
                    build_tile_outcome(&decompressed, class, geometry_stats, profile)
                })
            };

            layers_observed.extend(outcome.layer_names.iter().cloned());
            // Retain a bounded diagnostic sample while counting every finding.
            tile_error_count += outcome.findings.len() as u64;
            let room = MAX_TILE_ERRORS.saturating_sub(tile_errors.len());
            tile_errors.extend(
                outcome
                    .findings
                    .iter()
                    .take(room)
                    .map(|problem| TileFinding {
                        z,
                        x,
                        y,
                        finding: Arc::clone(problem),
                    }),
            );

            if let (Some(stats), Some(delta)) = (stats.as_mut(), outcome.geometry_stats.as_ref()) {
                ocean::add_zoom_stats(stats.per_zoom.entry(z).or_default(), delta);
            }

            tiles_checked += 1;
        }
    }

    let passed = tile_error_count == 0;

    Ok(VerifyReport {
        tiles_checked,
        unique_blobs: u64::try_from(unique_blobs.len()).unwrap_or(u64::MAX),
        directory_runs: u64::try_from(runs.len()).unwrap_or(u64::MAX),
        addressed_per_zoom,
        unique_payloads,
        tile_errors,
        tile_error_count,
        layers_observed,
        layers_declared,
        passed,
        geometry_stats: stats,
    })
}

fn build_tile_outcome(
    data: &[u8],
    class: ValidationClass,
    collect_stats: bool,
    profile: Option<Profile>,
) -> CachedTileOutcome {
    let mut outcome = CachedTileOutcome {
        layer_names: Vec::new(),
        findings: Vec::new(),
        geometry_stats: None,
    };
    // One strict parse feeds every check below. A tile that does not parse
    // reports only that: the checks have nothing well formed to read.
    let tile = match parse_checked_tile(data) {
        Ok(tile) => tile,
        Err(error) => {
            outcome.findings.push(Arc::new(Finding::Mvt(error)));
            return outcome;
        }
    };
    if tile.is_empty() {
        outcome.findings.push(Arc::new(Finding::NoLayers));
    }
    for layer in &tile {
        if layer.message.name.is_empty() {
            outcome.findings.push(Arc::new(Finding::EmptyLayerName));
        }
        outcome.layer_names.push(layer.message.name.to_string());
    }

    if let Err(error) = validate_tile_layers(&tile, class, profile) {
        outcome.findings.push(Arc::new(error));
    }
    ocean::check_rings(&tile, &mut outcome.findings);
    if collect_stats {
        let mut collected = GeometryStats::default();
        ocean::collect_stats(&tile, class.z, &mut collected);
        outcome.geometry_stats = collected.per_zoom.remove(&class.z);
    }
    outcome
}

/// Geometry, extent, paint order and attributes, one layer at a time in wire
/// order: the first violation in that walk is the tile's one finding.
/// Running the two checks as whole-tile passes instead would name a later
/// layer's geometry fault ahead of an earlier layer's order fault.
fn validate_tile_layers(
    tile: &[CheckedLayer<'_>],
    class: ValidationClass,
    profile: Option<Profile>,
) -> Result<(), Finding> {
    for layer in tile {
        geometry::check_layer(layer, class)?;
        paint_order::check_layer(layer)?;
        paint_order::check_descending(layer)?;
        check_layer_fields(layer, profile)?;
    }
    Ok(())
}

/// The keys a layer may carry under the archive's recorded profile. An
/// archive with no `elivagar` member (the world ocean artifact) records no
/// profile; it is held only to fields every profile agrees on, and a layer
/// whose fields depend on the profile is refused there.
fn declared_keys(layer: Layer, profile: Option<Profile>) -> Option<&'static [AttrKey]> {
    match profile {
        Some(profile) => Some(layer.allowed_keys(profile)),
        None => layer
            .fields_are_profile_independent()
            .then(|| layer.allowed_keys(Profile::Shortbread1_0)),
    }
}

/// The profile the archive records in `elivagar.config.profile`, or `None`
/// for an archive with no `elivagar` member. Provenance that is present but
/// names no known profile is a metadata error, never read as either.
/// The member is read through the provenance extractor, so a schema this
/// build does not know, or a block missing a section, is refused rather than
/// read with today's meanings.
fn recorded_profile(parsed: &serde_json::Value) -> Result<Option<Profile>, VerifyError> {
    use crate::provenance::{ContractState, extract_contract_from_value};
    let refuse =
        |why: String| VerifyError::Metadata(crate::DecodeError::malformed("metadata schema", why));
    let doc = match extract_contract_from_value(parsed) {
        ContractState::Absent => return Ok(None),
        ContractState::Contract(doc) => doc,
        ContractState::UnknownSchema(schema) => {
            return Err(refuse(format!(
                "unknown elivagar provenance schema {schema}"
            )));
        }
        ContractState::Incomplete(field) => {
            return Err(refuse(format!("elivagar provenance has no {field}")));
        }
        ContractState::Invalid | ContractState::Unavailable(_) => {
            return Err(refuse("elivagar provenance is not readable".to_owned()));
        }
    };
    let recorded = doc
        .config
        .get("profile")
        .and_then(serde_json::Value::as_str);
    recorded
        .and_then(Profile::from_recorded)
        .map(Some)
        .ok_or_else(|| {
            VerifyError::Metadata(crate::DecodeError::malformed(
                "metadata schema",
                format!("elivagar.config.profile names no known profile: {recorded:?}"),
            ))
        })
}

fn check_layer_fields(layer: &CheckedLayer<'_>, profile: Option<Profile>) -> Result<(), Finding> {
    use crate::mvt::message::ValueMessage;
    use crate::shortbread::ValueType;
    let reject = |detail: String| {
        Finding::Mvt(crate::DecodeError::malformed(
            format!("[{}] attribute schema", layer.message.name),
            detail,
        ))
    };
    let canonical =
        Layer::from_name(layer.message.name).ok_or_else(|| reject("unknown layer".to_owned()))?;
    let allowed = declared_keys(canonical, profile).ok_or_else(|| {
        reject("its fields depend on the profile, and the archive records none".to_owned())
    })?;
    for name in &layer.message.keys {
        if !AttrKey::from_name(name).is_some_and(|key| allowed.contains(&key)) {
            return Err(reject(format!("undeclared key {name:?}")));
        }
    }
    for (idx, feature) in layer.features.iter().enumerate() {
        for &(key_idx, value_idx) in &feature.tags {
            let name = layer.message.keys[key_idx];
            let key = AttrKey::from_name(name).expect("key checked above");
            let observed = match layer.values[value_idx] {
                ValueMessage::String(_) => ValueType::Str,
                ValueMessage::Float(_) | ValueMessage::Double(_) => ValueType::Float,
                ValueMessage::Int(_) | ValueMessage::UInt(_) | ValueMessage::SInt(_) => {
                    ValueType::Int
                }
                ValueMessage::Bool(_) => ValueType::Bool,
            };
            if observed != key.value_type() {
                return Err(reject(format!(
                    "feat {idx} key {name:?}: expected {:?}, got {observed:?}",
                    key.value_type()
                )));
            }
        }
    }
    Ok(())
}

fn extract_declared_layers(
    parsed: &serde_json::Value,
    profile: Option<Profile>,
) -> Result<Vec<String>, VerifyError> {
    let vector_layers = parsed
        .get("vector_layers")
        .ok_or_else(|| {
            VerifyError::Metadata(crate::DecodeError::malformed(
                "metadata schema",
                "missing 'vector_layers' key",
            ))
        })?
        .as_array()
        .ok_or_else(|| {
            VerifyError::Metadata(crate::DecodeError::malformed(
                "metadata schema",
                "'vector_layers' is not an array",
            ))
        })?;

    let mut names = Vec::with_capacity(vector_layers.len());
    for layer in vector_layers {
        let id = layer.get("id").and_then(|v| v.as_str()).ok_or_else(|| {
            VerifyError::Metadata(crate::DecodeError::malformed(
                "metadata schema",
                "vector_layers entry missing 'id' string",
            ))
        })?;
        let canonical = crate::shortbread::Layer::from_name(id).ok_or_else(|| {
            VerifyError::Metadata(crate::DecodeError::malformed(
                "metadata schema",
                format!("unknown layer {id:?}"),
            ))
        })?;
        if declared_keys(canonical, profile).is_none() {
            return Err(VerifyError::Metadata(crate::DecodeError::malformed(
                "metadata schema",
                format!("[{id}] fields depend on the profile, and the archive records none"),
            )));
        }
        let expected =
            serde_json::json!(canonical.fields(profile.unwrap_or(Profile::Shortbread1_0)));
        if layer.get("fields") != Some(&expected) {
            return Err(VerifyError::Metadata(crate::DecodeError::malformed(
                "metadata schema",
                format!("[{id}] fields differ from canonical declarations"),
            )));
        }
        names.push(id.to_string());
    }
    Ok(names)
}

// Rejected payload bytes are findings; operational and opaque failures abort.
fn payload_finding(error: crate::DecodeError) -> Result<Arc<Finding>, VerifyError> {
    match error.kind() {
        crate::DecodeErrorKind::Malformed | crate::DecodeErrorKind::Unsupported => {
            Ok(Arc::new(Finding::Payload(error)))
        }
        crate::DecodeErrorKind::Io | crate::DecodeErrorKind::Failed => {
            Err(VerifyError::Decode(error))
        }
    }
}

impl From<VerifyError> for crate::PipelineError {
    fn from(error: VerifyError) -> Self {
        match error {
            VerifyError::Io(e) => e.into(),
            VerifyError::Decode(e) | VerifyError::Container(e) | VerifyError::Metadata(e) => {
                e.into()
            }
        }
    }
}

impl From<crate::DecodeError> for VerifyError {
    fn from(error: crate::DecodeError) -> Self {
        Self::Decode(error)
    }
}

impl std::error::Error for VerifyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Decode(error) => Some(error),
            Self::Container(error) | Self::Metadata(error) => Some(error),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::geometry::MVT_DELTA_LIMIT_SEAM;
    use super::*;
    use crate::archive::{LonLatBbox, MapCenter, PmtilesConfig, PmtilesWriter};
    use crate::mvt::decode::{self, GeometryError, Words};
    use crate::mvt::{FixtureFeature as Feature, FixtureLayer, GeomType, Value, encode_tile};
    use flate2::Compression;
    use std::error::Error as _;

    fn validate_geometry_commands(
        commands: &[u32],
        geom_type: u8,
        class: ValidationClass,
        raw_byte_len: usize,
    ) -> Result<(), crate::DecodeError> {
        geometry::validate_geometry(Words::slice(commands), geom_type, class, raw_byte_len)
    }

    fn validate_mvt_geometry(data: &[u8], class: ValidationClass) -> Result<(), Finding> {
        validate_tile_layers(
            &parse_checked_tile(data).map_err(Finding::Mvt)?,
            class,
            Some(Profile::Shortbread1_0),
        )
    }

    fn geometry_limit(error: &crate::DecodeError) -> Option<&GeometryLimitError> {
        error.source()?.downcast_ref()
    }

    #[allow(clippy::needless_pass_by_value)] // callers pass a fresh literal
    fn assert_grammar_error(error: &crate::DecodeError, expected: GeometryError) {
        assert_eq!(
            error
                .source()
                .and_then(|cause| cause.downcast_ref::<GeometryError>()),
            Some(&expected),
            "{error:?}"
        );
    }

    fn is_full_tile_rect(ring: &[(i32, i32)]) -> bool {
        ocean::is_full_tile_rect_with_extent(ring, MVT_EXTENT)
    }

    fn structure_findings(data: &[u8], class: ValidationClass) -> Vec<Arc<Finding>> {
        build_tile_outcome(data, class, false, Some(Profile::Shortbread1_0)).findings
    }

    fn xy_to_tile_id(z: u8, x: u32, y: u32) -> u64 {
        TileId::at(z, x, y).raw()
    }
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn metadata_requires_the_complete_canonical_field_map() {
        let fields = crate::shortbread::Layer::BoundaryLabels.fields(Profile::Shortbread1_0);
        let valid =
            serde_json::json!({"vector_layers": [{"id": "boundary_labels", "fields": fields}]});
        assert!(extract_declared_layers(&valid, None).is_ok());
        for fields in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({"admin_level": "Number"}),
            serde_json::json!({"admin_level": "String", "way_area": "Number",
                "name": "String", "name_en": "String", "name_de": "String"}),
        ] {
            let bad =
                serde_json::json!({"vector_layers": [{"id": "boundary_labels", "fields": fields}]});
            assert!(extract_declared_layers(&bad, None).is_err());
        }
        let mut extra = valid;
        extra["vector_layers"][0]["fields"]["unexpected"] = serde_json::json!("String");
        assert!(extract_declared_layers(&extra, None).is_err());
    }

    #[test]
    fn observed_fields_require_layer_membership_and_exact_numeric_types() {
        for (name, key, value, valid) in [
            ("water_polygons", "way_area", Value::Double(3.0), true),
            ("water_polygons", "way_area", Value::Int(3), false),
            ("buildings", "dummy", Value::Int(1), true),
            ("buildings", "height", Value::Double(3.0), false),
            ("place_labels", "population", Value::Int(3), true),
            ("place_labels", "population", Value::Double(3.0), false),
            ("water_lines", "bridge", Value::Bool(true), true),
            (
                "water_lines",
                "bridge",
                Value::String("yes".to_owned()),
                false,
            ),
            (
                "water_lines",
                "kind",
                Value::String("river".to_owned()),
                true,
            ),
            (
                "buildings",
                "kind",
                Value::String("river".to_owned()),
                false,
            ),
            ("buildings", "unknown", Value::Int(3), false),
        ] {
            let mut layer = FixtureLayer::new(name);
            let k = layer.intern_key(key);
            let v = layer.intern_value(value);
            layer.add_feature(Feature {
                id: None,
                geom_type: GeomType::Point,
                geometry: vec![9, 0, 0],
                tags: vec![(k, v)],
            });
            let bytes = encode_tile(&[&layer]);
            let checked = parse_checked_tile(&bytes).expect("valid MVT");
            assert_eq!(
                check_layer_fields(&checked[0], Some(Profile::Shortbread1_0)).is_ok(),
                valid,
                "{name}.{key}"
            );
        }
    }

    /// Streets declares different fields per profile: the recorded profile
    /// picks the map, and an archive with no provenance cannot declare it.
    #[test]
    fn streets_fields_follow_the_recorded_profile() {
        let streets = |profile| {
            serde_json::json!({"vector_layers": [{"id": "streets",
                "fields": Layer::Streets.fields(profile)}]})
        };
        let v10 = streets(Profile::Shortbread1_0);
        let v11 = streets(Profile::Shortbread1_1);
        assert!(extract_declared_layers(&v10, Some(Profile::Shortbread1_0)).is_ok());
        assert!(extract_declared_layers(&v11, Some(Profile::Shortbread1_1)).is_ok());
        assert!(extract_declared_layers(&v11, Some(Profile::Shortbread1_0)).is_err());
        assert!(extract_declared_layers(&v10, Some(Profile::Shortbread1_1)).is_err());
        assert!(extract_declared_layers(&v10, None).is_err());

        let mut layer = FixtureLayer::new("streets");
        let k = layer.intern_key("foot");
        let v = layer.intern_value(Value::String("yes".to_owned()));
        layer.add_feature(Feature {
            id: None,
            geom_type: GeomType::Point,
            geometry: vec![9, 0, 0],
            tags: vec![(k, v)],
        });
        let bytes = encode_tile(&[&layer]);
        let checked = parse_checked_tile(&bytes).expect("valid MVT");
        assert!(check_layer_fields(&checked[0], Some(Profile::Shortbread1_1)).is_ok());
        assert!(check_layer_fields(&checked[0], Some(Profile::Shortbread1_0)).is_err());
        assert!(check_layer_fields(&checked[0], None).is_err());
    }

    #[test]
    fn the_profile_is_read_from_provenance() {
        let with = |profile: serde_json::Value| {
            recorded_profile(&serde_json::json!({"elivagar": {"schema": 1, "input": {},
                "config": {"profile": profile}, "build": {}}}))
        };
        assert_eq!(recorded_profile(&serde_json::json!({})).ok(), Some(None));
        assert_eq!(
            with(serde_json::json!("shortbread-1.1")).ok(),
            Some(Some(Profile::Shortbread1_1))
        );
        assert_eq!(
            with(serde_json::json!("shortbread")).ok(),
            Some(Some(Profile::Shortbread1_0))
        );
        assert!(with(serde_json::json!("shortbread-1.2")).is_err());
        assert!(with(serde_json::Value::Null).is_err());
        assert!(recorded_profile(&serde_json::json!({"elivagar": {}})).is_err());
        assert!(
            recorded_profile(&serde_json::json!({"elivagar": {"schema": 99, "input": {},
                "config": {"profile": "shortbread-1.1"}, "build": {}}}))
            .is_err()
        );
    }

    #[test]
    fn payload_failures_keep_evidence_and_sources() {
        use std::error::Error;
        let error = payload_finding(crate::DecodeError::from(io::Error::from_raw_os_error(5)))
            .expect_err("operational failure must abort");
        assert!(
            error
                .source()
                .expect("decode cause")
                .source()
                .expect("original cause")
                .is::<io::Error>()
        );
        assert_eq!(
            crate::PipelineError::from(error).kind(),
            crate::ErrorKind::Io
        );
        let error = payload_finding(crate::DecodeError::from(io::Error::other("opaque")))
            .expect_err("opaque failure must abort");
        assert_eq!(
            crate::PipelineError::from(error).kind(),
            crate::ErrorKind::Failed
        );
        let finding = payload_finding(crate::DecodeError::malformed("gzip", "bad bytes"))
            .expect("rejected bytes are findings");
        assert!(
            matches!(&*finding, Finding::Payload(e) if e.kind() == crate::DecodeErrorKind::Malformed)
        );
        let error =
            extract_declared_layers(&serde_json::json!({}), None).expect_err("missing schema");
        assert!(
            matches!(&error, VerifyError::Metadata(e) if e.kind() == crate::DecodeErrorKind::Malformed)
        );
        assert_eq!(
            crate::PipelineError::from(error).kind(),
            crate::ErrorKind::InputRefused
        );
        let error = VerifyError::Metadata(crate::DecodeError::caused(
            "metadata JSON",
            serde_json::from_str::<serde_json::Value>("{").expect_err("bad JSON"),
        ));
        assert!(
            error
                .source()
                .expect("decode")
                .source()
                .expect("JSON cause")
                .is::<serde_json::Error>()
        );
    }

    #[test]
    fn findings_preserve_paint_order_reason_and_feature() {
        let outcome = build_tile_outcome(
            &land_tile(&["forest", "residential"]),
            ValidationClass::for_tile(11, 1),
            false,
            Some(Profile::Shortbread1_0),
        );
        assert!(matches!(
            &*outcome.findings[0],
            Finding::PaintOrder {
                feature: 1,
                cause: PaintOrderError::DecreasingRank {
                    rank: 0,
                    previous: 5
                },
                ..
            }
        ));
        let outcome = build_tile_outcome(
            &land_tile(&["unknown"]),
            ValidationClass::for_tile(11, 1),
            false,
            Some(Profile::Shortbread1_0),
        );
        assert!(matches!(
            &*outcome.findings[0],
            Finding::PaintOrder {
                cause: PaintOrderError::UnknownLandKind(_),
                ..
            }
        ));
    }

    #[test]
    fn diagnostic_cap_does_not_stop_traversal() {
        let mut writer = PmtilesWriter::new(
            PmtilesConfig::new(
                4,
                4,
                LonLatBbox {
                    west: -180.0,
                    south: -85.0,
                    east: 180.0,
                    north: 85.0,
                },
                MapCenter {
                    lon: 0.0,
                    lat: 0.0,
                    zoom: 4,
                },
            )
            .expect("config"),
        );
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(b"not MVT").expect("gzip");
        let bad = gzip.finish().expect("finish");
        for id in 85..190 {
            let (z, x, y) = tile_coord(id);
            writer.add_tile(z, x, y, &bad).expect("tile");
        }
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&land_tile(&["residential"])).expect("gzip");
        let good = gzip.finish().expect("finish");
        let (z, x, y) = tile_coord(190);
        writer.add_tile(z, x, y, &good).expect("last tile");
        let dir = crate::SCRATCH.dir(module_path!(), "diagnostic_cap_does_not_stop_traversal");
        let path = dir.as_path().join("cap.pmtiles");
        writer.write_to(&path).expect("archive");
        let report = verify(&path).expect("completed verification");
        assert_eq!(report.tiles_checked, 106);
        assert_eq!(report.tile_errors.len(), MAX_TILE_ERRORS);
        assert_eq!(report.tile_error_count, 105);
        assert!(report.layers_observed.contains("land"));
        assert!(!report.passed);
        let report = verify_opts_unique(&path, false, true).expect("unique verification");
        assert_eq!(report.addressed_per_zoom[4], 106);
        assert!(report.layers_observed.contains("land"));
        assert!(!report.passed);
    }

    fn land_tile(kinds: &[&str]) -> Vec<u8> {
        let mut layer = FixtureLayer::new("land");
        let key = layer.intern_key("kind");
        for (id, kind) in kinds.iter().enumerate() {
            let value = layer.intern_value(Value::String((*kind).to_string()));
            layer.add_feature(Feature {
                id: Some(id as u64),
                geom_type: GeomType::Point,
                geometry: vec![9, 0, 0],
                tags: vec![(key, value)],
            });
        }
        encode_tile(&[&layer])
    }

    #[test]
    fn full_tile_rect_detects_buffered_fill() {
        let ring = vec![
            (-128, -128),
            (4224, -128),
            (4224, 4224),
            (-128, 4224),
            (-128, -128),
        ];
        assert!(is_full_tile_rect(&ring));
    }

    #[test]
    fn full_tile_rect_rejects_partial_and_non_rect() {
        // Covers extent but 5 distinct vertices (not a pure rectangle).
        let ring = vec![
            (-128, -128),
            (4224, -128),
            (4224, 4224),
            (2000, 4224),
            (-128, 4000),
            (-128, -128),
        ];
        assert!(!is_full_tile_rect(&ring));
        // Rectangle but does not cover the full extent.
        let ring = vec![(0, 0), (2048, 0), (2048, 2048), (0, 2048), (0, 0)];
        assert!(!is_full_tile_rect(&ring));
    }

    #[inline]
    fn cmd(id: u32, count: u32) -> u32 {
        id | (count << 3)
    }

    #[inline]
    fn zz(v: i64) -> u32 {
        let n = ((v << 1) ^ (v >> 63)).cast_unsigned();
        u32::try_from(n).expect("zigzag value should fit in u32 for test cases")
    }

    #[test]
    fn geometry_rejects_unknown_command_id() {
        let err =
            validate_geometry_commands(&[cmd(4, 1)], 2, ValidationClass::for_tile(10, 1), 1000)
                .expect_err("unknown command id should fail");
        assert!(matches!(
            err.source()
                .and_then(|cause| cause.downcast_ref::<GeometryError>()),
            Some(GeometryError::UnknownCommand(4))
        ));
    }

    #[test]
    fn geometry_rejects_zero_repeat_count() {
        let err =
            validate_geometry_commands(&[cmd(1, 0)], 2, ValidationClass::for_tile(10, 1), 1000)
                .expect_err("zero repeat count should fail");
        assert_grammar_error(&err, GeometryError::ZeroRepeatCount);
    }

    #[test]
    fn geometry_rejects_linestring_line_to_before_move_to() {
        let commands = vec![cmd(2, 1), zz(1), zz(0)];
        let err = validate_geometry_commands(&commands, 2, ValidationClass::for_tile(10, 1), 1000)
            .expect_err("LineTo without MoveTo should fail");
        assert_grammar_error(&err, GeometryError::LineStringLineToWithoutMoveTo);
    }

    #[test]
    fn geometry_rejects_linestring_moveto_count_not_one() {
        let commands = vec![cmd(1, 2), zz(0), zz(0), zz(1), zz(1)];
        let err = validate_geometry_commands(&commands, 2, ValidationClass::for_tile(10, 1), 1000)
            .expect_err("linestring MoveTo count other than one should fail");
        assert_grammar_error(&err, GeometryError::LineStringMoveToCount);
    }

    #[test]
    fn geometry_accepts_repeated_linestring_command_sequences() {
        let commands = vec![
            cmd(1, 1),
            zz(0),
            zz(0),
            cmd(2, 1),
            zz(1),
            zz(0),
            cmd(1, 1),
            zz(1),
            zz(1),
            cmd(2, 1),
            zz(0),
            zz(1),
        ];
        validate_geometry_commands(&commands, 2, ValidationClass::for_tile(10, 1), 1000)
            .expect("multilinestring command sequences should pass");
    }

    #[test]
    fn checked_polygon_decoder_rejects_coordinate_overflow() {
        let commands = vec![
            cmd(1, 1),
            u32::MAX - 1,
            zz(0),
            cmd(2, 2),
            zz(1),
            zz(0),
            zz(1),
            zz(0),
        ];
        let err = decode::decode_polygon_rings(Words::slice(&commands))
            .expect_err("coordinate addition overflow should fail");
        assert_eq!(err, GeometryError::CoordinateOverflow("x"));
    }

    #[test]
    fn geometry_rejects_polygon_moveto_count_not_one() {
        let commands = vec![cmd(1, 2), zz(0), zz(0), zz(1), zz(1)];
        let err = validate_geometry_commands(&commands, 3, ValidationClass::for_tile(10, 1), 1000)
            .expect_err("polygon MoveTo count != 1 should fail");
        assert_grammar_error(&err, GeometryError::PolygonMoveToCount);
    }

    #[test]
    fn geometry_rejects_closepath_in_non_polygon() {
        let commands = vec![cmd(1, 1), zz(0), zz(0), cmd(7, 1)];
        let err = validate_geometry_commands(&commands, 2, ValidationClass::for_tile(10, 1), 1000)
            .expect_err("ClosePath in non-polygon should fail");
        assert_grammar_error(&err, GeometryError::ClosePathOutsidePolygon);
    }

    #[test]
    fn geometry_rejects_polygon_closepath_without_enough_points() {
        let commands = vec![cmd(1, 1), zz(0), zz(0), cmd(7, 1)];
        let err = validate_geometry_commands(&commands, 3, ValidationClass::for_tile(10, 1), 1000)
            .expect_err("polygon ClosePath without enough points should fail");
        assert_grammar_error(&err, GeometryError::PolygonRingTooShort);
    }

    #[test]
    fn geometry_rejects_polygon_missing_closepath() {
        let commands = vec![
            cmd(1, 1),
            zz(0),
            zz(0),
            cmd(2, 2),
            zz(1),
            zz(0),
            zz(0),
            zz(1),
        ];
        let err = validate_geometry_commands(&commands, 3, ValidationClass::for_tile(10, 1), 1000)
            .expect_err("polygon without ClosePath should fail");
        assert_grammar_error(&err, GeometryError::PolygonMissingClosePath);
    }

    #[test]
    fn geometry_rejects_absolute_coordinate_limit_exceeded() {
        // Three deltas at +65536 each stay within per-step delta limit but exceed
        // absolute coordinate guard on the third step.
        let commands = vec![
            cmd(1, 1),
            zz(0),
            zz(0),
            cmd(2, 3),
            zz(65_536),
            zz(0),
            zz(65_536),
            zz(0),
            zz(65_536),
            zz(0),
        ];
        let err = validate_geometry_commands(&commands, 2, ValidationClass::for_tile(10, 1), 1000)
            .expect_err("absolute coordinate limit should fail");
        assert!(matches!(
            geometry_limit(&err),
            Some(GeometryLimitError::Coordinate {
                x: 196_608,
                y: 0,
                limit: 131_072,
            })
        ));
    }

    #[test]
    fn geometry_rejects_command_count_above_byte_budget() {
        let commands = [cmd(1, 2), zz(0), zz(0), zz(1), zz(1)];
        let err = validate_geometry_commands(&commands, 1, ValidationClass::for_tile(10, 1), 2)
            .expect_err("point count above the byte budget should fail");
        assert!(matches!(
            geometry_limit(&err),
            Some(GeometryLimitError::CommandCount {
                command: "MoveTo",
                count: 2,
                limit: 1,
            })
        ));
    }

    #[test]
    fn geometry_seam_tile_uses_stricter_delta_limit() {
        // 20k delta is > seam limit (16384) but < non-seam limit (65536).
        let commands = vec![cmd(1, 1), zz(0), zz(0), cmd(2, 1), zz(20_000), zz(0)];

        // Non-seam tile passes.
        validate_geometry_commands(&commands, 2, ValidationClass::for_tile(4, 1), 1000)
            .expect("non-seam tile should allow 20k delta");

        // Seam tile fails.
        let err = validate_geometry_commands(&commands, 2, ValidationClass::for_tile(4, 0), 1000)
            .expect_err("seam tile should reject 20k delta");
        assert!(matches!(
            geometry_limit(&err),
            Some(GeometryLimitError::Delta {
                dx: 20_000,
                dy: 0,
                limit: MVT_DELTA_LIMIT_SEAM,
            })
        ));
    }

    #[test]
    fn verify_counts_run_tiles_and_groups_seam_geometry_errors() {
        let mut coordinates: Vec<(u32, u32)> =
            (0..4).flat_map(|x| (0..4).map(move |y| (x, y))).collect();
        coordinates.sort_unstable_by_key(|&(x, y)| xy_to_tile_id(2, x, y));
        let pair = coordinates
            .windows(2)
            .find(|pair| {
                let seam = |x| x == 0 || x == 3;
                seam(pair[0].0) != seam(pair[1].0)
            })
            .expect("z2 Hilbert order must cross a seam boundary");

        // Not a paint-order-checked layer: the delta must be the only error.
        let mut layer = FixtureLayer::new("water_lines");
        layer.add_feature(Feature {
            id: Some(1),
            geom_type: GeomType::LineString,
            geometry: vec![cmd(1, 1), zz(0), zz(0), cmd(2, 1), zz(20_000), zz(0)],
            tags: Vec::new(),
        });
        let tile = encode_tile(&[&layer]);
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&tile).expect("gzip tile");
        let gzip = gzip.finish().expect("finish gzip tile");

        let mut writer = PmtilesWriter::new(
            PmtilesConfig::new(
                2,
                2,
                LonLatBbox {
                    west: -180.0,
                    south: -85.0,
                    east: 180.0,
                    north: 85.0,
                },
                MapCenter {
                    lon: 0.0,
                    lat: 0.0,
                    zoom: 2,
                },
            )
            .expect("valid archive config"),
        );
        for &(x, y) in pair {
            writer.add_tile(2, x, y, &gzip).expect("add tile");
        }
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "verify_counts_run_tiles_and_groups_seam_geometry_errors",
        );
        let path = dir.as_path().join("mixed-seam-run.pmtiles");
        writer.write_to(&path).expect("write archive");

        let report = verify(&path).expect("verify archive");
        assert_eq!(report.tiles_checked, 2);
        assert_eq!(report.tile_errors.len(), 1);
        let seam_tile = pair
            .iter()
            .find(|&&(x, _)| x == 0 || x == 3)
            .expect("pair includes a seam tile");
        let error = &report.tile_errors[0];
        assert_eq!((error.z, error.x, error.y), (2, seam_tile.0, seam_tile.1));
        assert!(matches!(
            error.finding.as_ref(),
            Finding::Geometry { layer, feature: 0, cause }
                if layer == "water_lines"
                    && matches!(geometry_limit(cause), Some(GeometryLimitError::Delta { .. }))
        ));
    }

    #[test]
    fn verify_replays_shared_geometry_error_for_every_run_tile() {
        // Two consecutive-Hilbert interior tiles (same z, same non-seam
        // group) sharing one bad blob: the cached validation outcome must be
        // replayed per tile, exactly like the old per-tile loop.
        let mut coordinates: Vec<(u32, u32)> =
            (1..3).flat_map(|x| (0..4).map(move |y| (x, y))).collect();
        coordinates.sort_unstable_by_key(|&(x, y)| xy_to_tile_id(2, x, y));
        let pair = coordinates
            .windows(2)
            .find(|pair| {
                xy_to_tile_id(2, pair[1].0, pair[1].1) == xy_to_tile_id(2, pair[0].0, pair[0].1) + 1
            })
            .expect("interior z2 tiles include a consecutive pair");

        // Delta above even the non-seam limit, so the shared group errors.
        let mut layer = FixtureLayer::new("water_lines");
        layer.add_feature(Feature {
            id: Some(1),
            geom_type: GeomType::LineString,
            geometry: vec![cmd(1, 1), zz(0), zz(0), cmd(2, 1), zz(70_000), zz(0)],
            tags: Vec::new(),
        });
        let tile = encode_tile(&[&layer]);
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&tile).expect("gzip tile");
        let gzip = gzip.finish().expect("finish gzip tile");

        let mut writer = PmtilesWriter::new(
            PmtilesConfig::new(
                2,
                2,
                LonLatBbox {
                    west: -180.0,
                    south: -85.0,
                    east: 180.0,
                    north: 85.0,
                },
                MapCenter {
                    lon: 0.0,
                    lat: 0.0,
                    zoom: 2,
                },
            )
            .expect("valid archive config"),
        );
        for &(x, y) in pair {
            writer.add_tile(2, x, y, &gzip).expect("add tile");
        }
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "verify_replays_shared_geometry_error_for_every_run_tile",
        );
        let path = dir.as_path().join("shared-error-run.pmtiles");
        writer.write_to(&path).expect("write archive");

        let report = verify(&path).expect("verify archive");
        assert_eq!(report.tiles_checked, 2);
        assert_eq!(report.tile_errors.len(), 2);
        for (error, &(x, y)) in report.tile_errors.iter().zip(pair) {
            assert_eq!((error.z, error.x, error.y), (2, x, y));
            assert!(matches!(
                error.finding.as_ref(),
                Finding::Geometry { layer, feature: 0, cause }
                    if layer == "water_lines"
                        && matches!(geometry_limit(cause), Some(GeometryLimitError::Delta { .. }))
            ));
        }
    }

    #[test]
    fn order_check_flags_out_of_order_land_kinds() {
        let tile = land_tile(&["forest", "residential"]);
        let err = validate_mvt_geometry(&tile, ValidationClass::for_tile(11, 1))
            .expect_err("forest before residential must fail paint order validation");
        assert!(matches!(
            err,
            Finding::PaintOrder {
                layer,
                feature: 1,
                cause: PaintOrderError::DecreasingRank { rank: 0, previous: 5 },
            } if layer == "land"
        ));
    }

    fn labels_tile(layer: &str, key: &str, values: &[Option<Value>]) -> Vec<u8> {
        let mut fixture = FixtureLayer::new(layer);
        let key = fixture.intern_key(key);
        for (id, value) in values.iter().enumerate() {
            let tags = value
                .clone()
                .map(|v| (key, fixture.intern_value(v)))
                .into_iter()
                .collect();
            fixture.add_feature(Feature {
                id: Some(id as u64),
                geom_type: GeomType::Point,
                geometry: vec![9, 0, 0],
                tags,
            });
        }
        encode_tile(&[&fixture])
    }

    #[test]
    fn descending_check_fires_on_an_inversion_and_clears_ties() {
        let class = ValidationClass::for_tile(14, 1);
        let good = labels_tile(
            "water_polygons_labels",
            "way_area",
            &[
                Some(Value::Double(9.0)),
                Some(Value::Double(9.0)),
                Some(Value::Double(0.0)),
            ],
        );
        validate_mvt_geometry(&good, class).expect("descending with a tie passes");
        let zeros = labels_tile(
            "boundary_labels",
            "way_area",
            &[Some(Value::Double(0.0)), Some(Value::Double(-0.0))],
        );
        validate_mvt_geometry(&zeros, class).expect("the two zeros tie");

        let bad = labels_tile(
            "place_labels",
            "population",
            &[Some(Value::Int(5)), Some(Value::Int(6))],
        );
        let err = validate_mvt_geometry(&bad, class).expect_err("an increase fails");
        assert!(matches!(
            err,
            Finding::PaintOrder {
                layer,
                feature: 1,
                cause: PaintOrderError::IncreasingValue { .. },
            } if layer == "place_labels"
        ));

        let missing = labels_tile(
            "water_polygons_labels",
            "way_area",
            &[Some(Value::Double(1.0)), None],
        );
        let err = validate_mvt_geometry(&missing, class).expect_err("a missing value fails");
        assert!(matches!(
            err,
            Finding::PaintOrder {
                feature: 1,
                cause: PaintOrderError::MissingAttribute(_),
                ..
            }
        ));

        let unordered = labels_tile(
            "water_polygons",
            "way_area",
            &[Some(Value::Double(1.0)), Some(Value::Double(2.0))],
        );
        validate_mvt_geometry(&unordered, class).expect("water polygons are unordered");
    }

    #[test]
    fn layer_walk_reports_first_fault_across_both_checks() {
        // An order fault in the first layer and a geometry fault in the
        // second: the per-layer walk names the first layer's fault only.
        let mut land = FixtureLayer::new("land");
        let key = land.intern_key("kind");
        for kind in ["forest", "residential"] {
            let value = land.intern_value(Value::String(kind.to_string()));
            land.add_feature(Feature {
                id: None,
                geom_type: GeomType::Point,
                geometry: vec![9, 0, 0],
                tags: vec![(key, value)],
            });
        }
        let mut lines = FixtureLayer::new("water_lines");
        lines.add_feature(Feature {
            id: None,
            geom_type: GeomType::LineString,
            geometry: vec![cmd(1, 1), zz(0), zz(0), cmd(2, 1), zz(70_000), zz(0)],
            tags: Vec::new(),
        });
        let findings = structure_findings(
            &encode_tile(&[&land, &lines]),
            ValidationClass::for_tile(11, 1),
        );
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            matches!(
                findings[0].as_ref(),
                Finding::PaintOrder {
                    layer,
                    feature: 1,
                    cause: PaintOrderError::DecreasingRank { .. },
                } if layer == "land"
            ),
            "{findings:?}"
        );
    }

    #[test]
    fn street_order_is_not_checked_since_the_layer_tag_is_hidden() {
        // A bridge before a ground road of one class is a correct order when
        // the ground road carries a higher OSM `layer` tag, which no output
        // attribute shows, so neither order is a finding.
        for name in ["streets", "street_polygons"] {
            for bridge_first in [false, true] {
                let mut layer = FixtureLayer::new(name);
                let kind_key = layer.intern_key("kind");
                let kind = layer.intern_string_value("service");
                let bridge_key = layer.intern_key("bridge");
                let yes = layer.intern_value(Value::Bool(true));
                for bridge in [bridge_first, !bridge_first] {
                    let mut tags = vec![(kind_key, kind)];
                    if bridge {
                        tags.push((bridge_key, yes));
                    }
                    layer.add_feature(Feature {
                        id: None,
                        geom_type: GeomType::Point,
                        geometry: vec![9, 0, 0],
                        tags,
                    });
                }
                let tile = encode_tile(&[&layer]);
                let result = validate_mvt_geometry(&tile, ValidationClass::for_tile(14, 1));
                assert!(result.is_ok(), "{name}: {result:?}");
            }
        }
    }

    #[test]
    fn payload_structure_is_checked_strictly() {
        let class = ValidationClass::for_tile(11, 1);
        let clean = land_tile(&["residential"]);
        assert!(structure_findings(&clean, class).is_empty());
        // A field MVT does not name and a truncated tag both fail the tile.
        let mut foreign = clean.clone();
        foreign.extend_from_slice(&[8, 1]);
        let mut truncated = clean;
        truncated.push(0x80);
        for (tile, locus) in [(foreign, "MVT tile"), (truncated, "read tile tag")] {
            let findings = structure_findings(&tile, class);
            assert_eq!(findings.len(), 1, "{tile:?}");
            assert!(matches!(
                findings[0].as_ref(),
                Finding::Mvt(cause)
                    if cause.kind() == crate::DecodeErrorKind::Malformed && cause.locus() == locus
            ));
        }
    }

    #[test]
    fn order_check_fails_closed_on_undecodable_kind() {
        let mut layer = FixtureLayer::new("land");
        let key = layer.intern_key("kind");
        let value = layer.intern_value(Value::Bool(true));
        layer.add_feature(Feature {
            id: Some(1),
            geom_type: GeomType::Point,
            geometry: vec![9, 0, 0],
            tags: vec![(key, value)],
        });
        let tile = encode_tile(&[&layer]);
        let err = validate_mvt_geometry(&tile, ValidationClass::for_tile(11, 1))
            .expect_err("mistyped kind must fail closed");
        assert!(matches!(
            err,
            Finding::PaintOrder {
                layer,
                feature: 0,
                cause: PaintOrderError::WrongAttributeType { attribute, expected: "string" },
            } if layer == "land" && attribute == "kind"
        ));
    }
}
