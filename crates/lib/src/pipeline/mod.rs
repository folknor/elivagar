//! Tile generation from an OSM PBF to a Shortbread PMTiles v3 archive.
//!
//! [`run()`] resolves the run configuration and executes four phases in order.
//!
//! 1. **phase12** reads the PBF, builds node and way indices as needed, and
//!    emits matched OSM features into partitioned sort chunks. The relation
//!    tail finishes emission before the PBF checkpoint is written.
//! 2. **ocean** emits ocean features from the configured shapefiles into the
//!    same chunk store. A named world artifact limits computed emission to
//!    the extract boundary band. See [`crate::ocean::artifact`] for the
//!    artifact contract and assembly access.
//! 3. **sort** flushes remaining buffers, records chunk completion and
//!    prepares the partition source table. The k-way merge is deferred to
//!    assembly.
//! 4. **assemble** streams the merge through parallel partition readers,
//!    encodes MVT with gzip or Brotli (or uncompressed MLT with the `mlt`
//!    feature), and writes PMTiles in Hilbert order. Merge and decompression
//!    time is included in the partition reader counters. `assemble_reader_ns`
//!    is the maximum reader time across partitions.
//!
//! With a matching checkpoint, `--skip-to ocean` ([`SkipTo::Ocean`]) reuses
//! PBF chunks and regenerates ocean chunks. `--skip-to sort` ([`SkipTo::Sort`])
//! and `--skip-to assemble` ([`SkipTo::Assemble`]) reuse the completed chunk
//! set, including any computed ocean. Both prepare the partition source
//! table. `Assemble` does this as preparation for assembly and skips the
//! sort phase markers and timing report.
//!
//! The pipeline emits run and phase timings in milliseconds, assembly
//! feature-record and tile counts (including unique payloads), archive
//! bytes, and the sort writer's chunk count when available. Computed ocean
//! reports its total feature count. Tile format is 0 for MVT and 1 for MLT.
//! Tile compression is 0 for gzip, 1 for Brotli, and 2 for uncompressed MLT.
//!
//! The phase-end `*_rss_kb` counters sample the process-lifetime `VmHWM`
//! from `/proc/self/status`. `peak_rss_kb` is the maximum of the available
//! phase readings. The pipeline also snapshots glibc heap accounting via
//! [`crate::telemetry::emit_alloc_boundary`] at run and phase boundaries.

mod assemble;
mod boundary_prescan;
mod checkpoint;
mod ocean_build;
mod phase12;
mod relations;
pub(crate) mod stats;

use crate::archive;
use crate::geometry::projection::MercBbox;
use crate::ocean::OceanBand;
use crate::provenance::{Effective, InputIdentity};
use crate::shortbread;
use crate::sort::{self, FeatureOrder};
use crate::tiling::ZoomRange;

use pbfhogg::ElementReader;
use pbfhogg::host::{
    Diagnostics, Executor, Host, Invocation, MachineProbe, NoProcessActions, PageCachePolicy,
};
use pbfhogg::read::file_reader::FileReader;
use pbfhogg::read::input::PinnedInput;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::telemetry::{
    Phase, WAIT, emit_alloc_boundary, emit_counter, emit_counter_u64, emit_counter_usize,
    emit_run_counters, wait_span,
};
use std::time::{Duration, Instant};

pub use ocean_build::ocean_build;
use stats::Phase12Stats;

mod error;
pub use error::{ArtifactRefusal, ErrorKind, KeyMismatch, PipelineError, ResumeRefusal};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Which pipeline phase to skip to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipTo {
    /// Skip PBF read, reuse PBF chunks, re-run ocean + sort + assemble.
    Ocean,
    /// Skip PBF + ocean, reuse all chunks, re-run sort + assemble.
    Sort,
    /// Skip PBF + ocean + sort setup, reuse existing chunks, run assemble only.
    Assemble,
}

/// Ocean producer selected for the checkpointed chunk set.
///
/// Every arm that produces chunks carries the identity of what produced them,
/// so a `--skip-to` resume can refuse chunks built from different inputs
/// instead of blending two contracts into one archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OceanMode {
    None,
    Computed { key: crate::ocean::OceanSourceKey },
    Band { key: crate::ocean::OceanArtifactKey },
}

impl OceanMode {
    fn contract_kind(
        &self,
        low_zoom_source: Option<crate::provenance::ActiveLowZoomSource>,
    ) -> Result<crate::provenance::OceanContractKind, PipelineError> {
        match (self, low_zoom_source) {
            (Self::None, None) => Ok(crate::provenance::OceanContractKind::None),
            (Self::Computed { key }, Some(low_zoom_source)) => {
                Ok(crate::provenance::OceanContractKind::Shapefile {
                    low_zoom_source,
                    source_key: key.to_json(),
                })
            }
            (Self::Band { key }, Some(low_zoom_source)) => {
                Ok(crate::provenance::OceanContractKind::Artifact {
                    low_zoom_source,
                    artifact_key: key.to_json(),
                })
            }
            _ => Err(PipelineError::internal(
                "ocean mode and low-zoom source disagree",
            )),
        }
    }
}

/// Tile payload encoding format stored in PMTiles tile data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TilePayloadFormat {
    Mvt,
    Mlt,
}

/// Tile compression algorithm for MVT payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileCompression {
    Gzip,
    Brotli,
}

/// Configuration for the tile generation pipeline.
///
/// All paths are resolved relative to the current working directory.
/// The `tmp_dir` is created automatically if it does not exist.
pub struct TilegenConfig {
    /// Path to the input OpenStreetMap PBF file.
    pub pbf_path: PathBuf,
    /// Path for the output PMTiles v3 archive.
    pub output_path: PathBuf,
    /// Directory for temporary sort chunks and intermediate files.
    pub tmp_dir: PathBuf,
    /// The Shortbread version the run follows; recorded as `config.profile`
    /// and part of what a resume must match.
    pub profile: crate::shortbread::Profile,
    /// First zoom of the archive, at most `max_zoom`.
    ///
    /// The zoom bounds are a truncation window over the profile range
    /// `0..=tiling::MAX_ZOOM`: geometry is constructed over each layer's own
    /// zoom range and only emission is restricted, so a narrowed archive holds
    /// the same tiles a full build holds at those zooms; computed ocean
    /// follows the same rule on its fixed z7 and z14 pass grids. The ocean
    /// artifact refuses any window but the full range.
    pub min_zoom: u8,
    /// Last zoom of the archive, at most `tiling::MAX_ZOOM`.
    pub max_zoom: u8,
    /// Explicit ocean sources, or no ocean when absent.
    pub ocean: Option<crate::OceanInputs>,
    /// Skip to a later phase, reusing checkpoint data from a previous run.
    pub skip_to: Option<SkipTo>,
    /// Keep tile blob in memory instead of streaming to a temp file.
    /// Faster for small extracts, but uses more RAM at planet scale.
    pub in_memory: bool,
    /// Base compression level (gzip 0-9, Brotli 0-11). Lower = faster, larger output.
    /// Default: 6. Level 3-4 is noticeably faster with ~5% larger output.
    pub compression_level: u32,
    /// Force the compact in-RAM node store even if the PBF header doesn't
    /// declare `Sort.Type_then_ID`. Useful for PBFs that are sorted in practice
    /// but lack the header flag. Aborts with an error if nodes aren't monotonic.
    pub force_sorted: bool,
    /// Allow the flat node index when the PBF lacks `Sort.Type_then_ID` and
    /// `force_sorted` is false, regardless of input size, and bypass flat-index
    /// size guardrails. Unneeded with inline way coordinates. Expert debugging only.
    pub allow_unsafe_flat_index: bool,
    /// Worker sizing input, not a process-wide thread cap. The CLI sizes Rayon
    /// separately; library callers own their Rayon pool. Phase12 uses
    /// max(threads / 3, 1) decode workers and (threads / 4).clamp(2, 6) node
    /// workers in locations mode; way admission allows threads.max(8) blocks.
    /// Assembly derives partition workers from threads. Relation prepass, way
    /// dispatch and result drain also run on separate OS threads.
    /// There is no default here; the CLI's is
    /// [`crate::resources::default_threads`] (logical CPUs).
    pub threads: std::num::NonZeroUsize,
    /// Raw-byte budget for in-flight way processing, at least
    /// [`crate::resources::MIN_BUDGET`]. `None` = mode-aware default:
    /// - 128 MB (standard node-store path)
    /// - 4 GB (`locations_on_ways` mode)
    ///
    /// Safety net against individually huge blocks; the count ceiling
    /// (`threads.max(8)`) is the primary admission control.
    pub way_inflight_budget: Option<crate::resources::ByteBudget>,
    /// Entry cap for the PMTiles payload dedup map (`None` = 1M).
    /// Tile content is identical under any cap; past it, duplicate payloads
    /// are stored instead of referenced, costing archive bytes. The map costs
    /// ~56 bytes/entry of RAM. Not part of the provenance comparability
    /// contract for the same reason budgets are not: it cannot change what a
    /// consumer decodes from any tile.
    pub dedup_cap: Option<std::num::NonZeroUsize>,
    /// Byte budget per sort chunk, at least
    /// [`crate::resources::MIN_SORT_BUDGET`] (`None` = 1 GB).
    /// Records buffer in memory up to this limit, then flush as a sorted
    /// chunk file to disk. Lower values reduce peak RSS during PBF processing
    /// at the cost of more chunk files in the merge phase.
    pub sort_chunk_size: Option<crate::resources::ByteBudget>,
    /// Use pre-resolved node coordinates from way elements instead of building
    /// a node store. Requires a PBF produced by `pbfhogg add-locations-to-ways`.
    /// Always detected from the PBF header's `LocationsOnWays` optional
    /// feature. When true, this field asserts that the header declares it.
    pub locations_on_ways: bool,
    /// Tile payload format (`mvt` default, `mlt` planned).
    pub tile_format: TilePayloadFormat,
    /// Tile compression algorithm for MVT payloads (`gzip` default, `brotli` optional).
    pub tile_compression: TileCompression,
    /// Compression algorithm for sort chunk files. Reduces disk I/O at the
    /// cost of CPU. Useful at planet scale where sort data exceeds available RAM.
    ///
    /// Naming `sort::ChunkCompression` here does not by itself make `sort`
    /// public: the module is documented library surface on its own account
    /// (the chunk writer and readers and their `ChunkStoreError`), so moving
    /// this type out would narrow nothing.
    pub compress_sort_chunks: sort::ChunkCompression,
    /// Per-layer fanout caps: maximum distinct buffered bbox tiles a polygon
    /// feature, over all its world copies and relation components, may touch
    /// at any zoom. When exceeded, the feature is skipped at that zoom and
    /// every deeper one (reference/cli.md).
    /// An absent cap is uncapped. Only supported polygon layers accept caps.
    pub fanout_caps: crate::FanoutCaps,
    /// Simplification tolerance multiplier for polygon layers. 1.0 = standard
    /// (same tolerance as lines). Values > 1.0 simplify more aggressively,
    /// reducing sort record volume. Polygon fill rendering is less sensitive
    /// to vertex precision than stroked lines, so higher tolerances are safe.
    /// Expected sweet spot: 1.0-2.0. Default: 1.0 (no change).
    pub polygon_simplify_factor: crate::SimplifyFactor,
}

#[cfg(test)]
impl TilegenConfig {
    /// Small-fixture defaults. Tests that use the filesystem supply their own paths.
    pub(crate) fn for_test() -> Self {
        Self {
            pbf_path: PathBuf::from("unused.osm.pbf"),
            output_path: PathBuf::from("unused.pmtiles"),
            tmp_dir: PathBuf::from("unused"),
            profile: crate::shortbread::Profile::Shortbread1_0,
            min_zoom: 0,
            max_zoom: crate::tiling::MAX_ZOOM,
            ocean: None,
            skip_to: None,
            in_memory: true,
            compression_level: 6,
            force_sorted: false,
            allow_unsafe_flat_index: false,
            threads: std::num::NonZeroUsize::MIN,
            way_inflight_budget: None,
            dedup_cap: None,
            sort_chunk_size: None,
            locations_on_ways: false,
            tile_format: TilePayloadFormat::Mvt,
            tile_compression: TileCompression::Gzip,
            compress_sort_chunks: sort::ChunkCompression::None,
            fanout_caps: crate::FanoutCaps::default(),
            polygon_simplify_factor: crate::SimplifyFactor::default(),
        }
    }
}

const SORT_CHUNKS_DIR: &str = "sort_chunks";

/// The Shortbread tileset description handed to the archive writer: the
/// profile, not the container, owns the name, the `baselayer` type and which
/// layers an archive declares (every layer for an extract, the ocean layer
/// alone for the world ocean artifact).
pub(crate) fn shortbread_tileset(
    layers: &[shortbread::Layer],
    profile: shortbread::Profile,
) -> archive::Tileset {
    archive::Tileset {
        name: "Shortbread".to_owned(),
        layer_type: "baselayer".to_owned(),
        vector_layers: layers
            .iter()
            .map(|layer| archive::VectorLayer {
                id: layer.name().to_owned(),
                min_zoom: layer.min_zoom(),
                fields: layer.fields(profile),
            })
            .collect(),
    }
}

/// The tileset of the world ocean artifact, which holds the ocean layer
/// alone and claims no profile: the ocean layer is the same under every one.
pub(crate) fn ocean_tileset() -> archive::Tileset {
    debug_assert!(shortbread::Layer::Ocean.fields_are_profile_independent());
    shortbread_tileset(
        &[shortbread::Layer::Ocean],
        shortbread::Profile::Shortbread1_0,
    )
}

/// Effective encoding, resolved from the public config without changing its API.
/// The gzip default is ignored for MLT; brotli is rejected by run before IO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TileContract {
    Mvt {
        compression: TileCompression,
        level: u32,
    },
    Mlt,
}

impl TileContract {
    pub(crate) fn from_fields(
        format: TilePayloadFormat,
        compression: TileCompression,
        level: u32,
    ) -> Self {
        match format {
            TilePayloadFormat::Mvt => Self::Mvt { compression, level },
            TilePayloadFormat::Mlt => Self::Mlt,
        }
    }

    fn writer(self) -> (archive::TileDataFormat, archive::TileDataCompression) {
        use crate::archive::{TileDataCompression, TileDataFormat};
        match self {
            Self::Mvt { compression, .. } => (
                TileDataFormat::Mvt,
                match compression {
                    TileCompression::Gzip => TileDataCompression::Gzip,
                    TileCompression::Brotli => TileDataCompression::Brotli,
                },
            ),
            Self::Mlt => (TileDataFormat::Mlt, TileDataCompression::None),
        }
    }

    #[cfg(test)]
    pub(crate) fn provenance_json(self) -> serde_json::Value {
        serde_json::to_value(self).expect("tile contract is JSON serializable")
    }

    fn compression_counter(self) -> i64 {
        match self {
            Self::Mvt {
                compression: TileCompression::Gzip,
                ..
            } => 0,
            Self::Mvt {
                compression: TileCompression::Brotli,
                ..
            } => 1,
            Self::Mlt => 2,
        }
    }
}

/// The provenance `config.tile` member. MLT records only format and
/// compression: it has no gzip level or zoom compression policy.
impl serde::Serialize for TileContract {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let (format, compression) = self.writer();
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("format", &format.metadata_payload())?;
        map.serialize_entry("compression", &compression.metadata_value())?;
        if let Self::Mvt { level, .. } = self {
            map.serialize_entry("base_compression_level", level)?;
            map.serialize_entry("compression_policy", COMPRESSION_POLICY)?;
        }
        map.end()
    }
}

/// Version of the base-level to per-zoom compression mapping.
/// This is deliberately excluded from OceanArtifactKey: changing compression
/// effort preserves decoded MVT bytes. Run copies can use different levels;
/// a tile that takes the artifact's ocean layer is compressed once, under
/// the current policy, with that layer already appended.
/// Rotating the world artifact and corpus for a size-only change buys no
/// content safety. Changes to decoded content belong to OCEAN_POLICY_VERSION.
pub(crate) const COMPRESSION_POLICY: &str = "zoom-v1";

fn validate_compression_level(level: u32) -> Result<(), PipelineError> {
    validate_tile_compression_level(TileCompression::Gzip, level)
}

fn validate_tile_compression_level(
    compression: TileCompression,
    level: u32,
) -> Result<(), PipelineError> {
    let (algorithm, max) = match compression {
        TileCompression::Gzip => ("gzip", 9),
        TileCompression::Brotli => ("brotli", 11),
    };
    if level > max {
        return Err(PipelineError::config(format!(
            "{algorithm} compression level {level} exceeds maximum supported level {max}"
        )));
    }
    Ok(())
}

pub(super) fn compression_level_for_zoom(z: u8, compression_level: u32) -> u32 {
    match z {
        0..=8 => compression_level.clamp(9, 10),
        13..=crate::tiling::MAX_ZOOM => compression_level.min(3),
        _ => compression_level,
    }
}

#[cfg(test)]
#[test]
fn compression_level_validation_uses_each_codec_range() {
    for (compression, max, message) in [
        (TileCompression::Gzip, 9, "gzip compression level 10"),
        (TileCompression::Brotli, 11, "brotli compression level 12"),
    ] {
        assert!(validate_tile_compression_level(compression, 0).is_ok());
        assert!(validate_tile_compression_level(compression, max).is_ok());
        let error = validate_tile_compression_level(compression, max + 1)
            .expect_err("level above the codec maximum must be rejected");
        assert!(error.to_string().contains(message));
    }
    assert!(validate_compression_level(10).is_err());
}

/// Resolve the ocean producer from the config, or fail.
///
/// Nothing here degrades silently. Every input is named explicitly on the
/// command line, so a named artifact that cannot be activated is a mistake in
/// the invocation, not a cue to quietly build something else: this used to
/// print "Ocean artifact inactive" to stderr and carry on computing, and
/// brokkr reads nothing from tilegen's stderr under `--bench`, so a bench run
/// could switch ocean paths on four different conditions and leave no trace in
/// the results row, the sidecar, or the archive.
fn resolve_ocean(
    config: &TilegenConfig,
    tile: TileContract,
    window: ZoomRange,
) -> Result<ResolvedOcean, PipelineError> {
    let Some(plan) = crate::ocean::OceanPlan::new(
        config.ocean.as_ref().map(|o| o.full.as_path()),
        config.ocean.as_ref().and_then(|o| o.simplified.as_deref()),
        config.ocean.as_ref().and_then(|o| o.artifact.as_deref()),
    )
    .map_err(PipelineError::config)?
    else {
        return Ok(ResolvedOcean::None);
    };
    // Each distinct shapefile pair is scanned once, here: the key comes from
    // that scan and the passes parse only bytes verified against it.
    let Some(path) = plan.artifact() else {
        let inputs = plan
            .capture()
            .map_err(|e| PipelineError::io("ocean shapefile is unreadable", e))?;
        let key = inputs.source_key(window.first(), window.last());
        return Ok(ResolvedOcean::Computed { plan, inputs, key });
    };
    let (tile_format, tile_compression) = tile.writer();
    let decoder = crate::archive::TileDecoder::for_contract(
        tile_format.header_tile_type(),
        tile_compression.header_compression(),
    );
    if decoder.is_err()
        || !crate::ocean::artifact::artifact_serves_window(window.first(), window.last())
    {
        // The request's tile contract and window, not the artifact's bytes,
        // rule this out, so it is a config refusal.
        return Err(PipelineError::config(format!(
            "ocean artifact {} was named but cannot serve this run: it is built for the MVT + gzip + z0-14 contract, and this run is {:?} + {:?} + z{}-z{}. Drop the artifact from --ocean to compute the ocean instead.",
            path.display(),
            config.tile_format,
            config.tile_compression,
            window.first(),
            window.last(),
        )));
    }
    // Admission asks for the key only once its own checks pass, so the
    // capture stays behind them.
    let mut captured = None;
    let artifact = crate::ocean::OceanArtifact::admit(path, config.compression_level, || {
        let inputs = plan.capture()?;
        let key = inputs.artifact_key(config.compression_level);
        captured = Some(inputs);
        Ok(key)
    })?;
    let inputs = captured.ok_or_else(|| {
        PipelineError::internal("ocean artifact admitted without capturing its shapefiles")
    })?;
    Ok(ResolvedOcean::Artifact {
        plan,
        inputs,
        artifact,
    })
}

/// The ocean this run produces, resolved once at entry.
///
/// An artifact arm exists only with an admitted artifact, so no later step
/// re-pairs a key with a path. [`OceanMode`] is derived from this for the
/// checkpoint and provenance, which describe the run rather than hold it.
enum ResolvedOcean {
    None,
    Computed {
        plan: crate::ocean::OceanPlan,
        inputs: crate::ocean::OceanInputs,
        key: crate::ocean::OceanSourceKey,
    },
    Artifact {
        plan: crate::ocean::OceanPlan,
        inputs: crate::ocean::OceanInputs,
        artifact: crate::ocean::OceanArtifact,
    },
}

impl ResolvedOcean {
    fn mode(&self) -> OceanMode {
        match self {
            Self::None => OceanMode::None,
            Self::Computed { key, .. } => OceanMode::Computed { key: key.clone() },
            Self::Artifact { artifact, .. } => OceanMode::Band {
                key: artifact.key().clone(),
            },
        }
    }

    /// The identity of the ocean chunks this run produces, as the completion
    /// record stores it. The key is the one the passes are hashed under: the
    /// run window for computed ocean, the artifact's fixed z0-z14 for a band.
    fn chunks(&self) -> checkpoint::OceanChunks {
        match self {
            Self::None => checkpoint::OceanChunks::None,
            Self::Computed { key, .. } => checkpoint::OceanChunks::Computed {
                source_key: key.clone(),
            },
            Self::Artifact { artifact, .. } => checkpoint::OceanChunks::Band {
                source_key: artifact.key().source.clone(),
            },
        }
    }

    fn plan(&self) -> Option<&crate::ocean::OceanPlan> {
        match self {
            Self::None => None,
            Self::Computed { plan, .. } | Self::Artifact { plan, .. } => Some(plan),
        }
    }

    fn inputs(&self) -> Option<&crate::ocean::OceanInputs> {
        match self {
            Self::None => None,
            Self::Computed { inputs, .. } | Self::Artifact { inputs, .. } => Some(inputs),
        }
    }

    fn low_zoom_source(&self, min_zoom: u8) -> Option<crate::provenance::ActiveLowZoomSource> {
        self.plan().map(|plan| plan.low_zoom_source(min_zoom))
    }
}

// Note on extract consumption (adjudicated 2026-07-12): artifact-served
// interior tiles are NOT byte- or geometry-identical to the extract-computed
// ones - the pyramid's root-cell selection and recursive buffered-range
// bisection depend on each piece's clipped extent, so a world-clipped piece descends with a
// different seam structure (denmark: 27 structural ocean diffs vs the
// computed baseline, displacements mostly 10-97 units). Both renderings pass
// every machine gate and the human viewer gate judged the artifact output
// equivalent, so extracts DO consume the artifact and the committed corpus
// baseline (corpus/<dataset>/) is artifact-active: its contract records the
// artifact key, so a gate run must carry the same data/ocean-tiles.pmtiles the
// baseline was captured from, and rotating the artifact forces a corpus
// rotation (corpus check refuses on the key until then).

// ---------------------------------------------------------------------------
// RSS helpers
// ---------------------------------------------------------------------------

/// Read peak resident set size (VmHWM) from `/proc/self/status`.
/// Returns `None` on non-Linux platforms or if parsing fails.
///
/// NOTE: VmHWM is the process-lifetime high-water mark - it never decreases.
/// Per-phase values (phase12_rss_kb, ocean_rss_kb, etc.) are therefore
/// monotonically non-decreasing. This is intentional: each value shows the
/// cumulative peak RSS up to that phase, not the phase's isolated contribution.
fn peak_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest.trim().strip_suffix("kB")?.trim().parse().ok();
        }
    }
    None
}

fn emit_allocator_boundary(name: &str) {
    emit_alloc_boundary(name);
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// The run's zoom window, the one place the config's two numbers become a
/// validated range. An excessive `max_zoom` is reported before a reversed pair.
fn zoom_window(min_zoom: u8, max_zoom: u8) -> Result<ZoomRange, PipelineError> {
    if max_zoom > crate::tiling::MAX_ZOOM {
        return Err(PipelineError::config(format!(
            "max_zoom {} exceeds maximum supported zoom level {}",
            max_zoom,
            crate::tiling::MAX_ZOOM
        )));
    }
    ZoomRange::new(min_zoom, max_zoom).ok_or_else(|| {
        PipelineError::config(format!(
            "min_zoom {min_zoom} is greater than max_zoom {max_zoom}"
        ))
    })
}

/// Validated request parts shared by execution, checkpoints and provenance.
/// No phase accepts the caller DTO after this boundary.
pub(crate) struct RunPlan {
    window: ZoomRange,
    contract: crate::provenance::ContractConfig,
    ocean: ResolvedOcean,
    resources: crate::resources::Resources,
    pbf_path: PathBuf,
    output_path: PathBuf,
    tmp_dir: PathBuf,
    skip_to: Option<SkipTo>,
    in_memory: bool,
    compress_sort_chunks: sort::ChunkCompression,
    force_sorted: bool,
    allow_unsafe_flat_index: bool,
    locations_on_ways: bool,
}

impl RunPlan {
    fn resolve(config: &TilegenConfig) -> Result<Self, PipelineError> {
        if config
            .pbf_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none()
        {
            return Err(PipelineError::config(
                "input PBF path must have a UTF-8 filename so archive provenance can identify it",
            ));
        }
        if config.tile_format == TilePayloadFormat::Mlt
            && config.tile_compression == TileCompression::Brotli
        {
            return Err(PipelineError::config(
                "MLT payloads are uncompressed; brotli is MVT only",
            ));
        }
        #[cfg(not(feature = "mlt"))]
        if config.tile_format == TilePayloadFormat::Mlt {
            return Err(PipelineError::config(
                "--tile-format mlt requires a build with the `mlt` feature",
            ));
        }
        if config.tile_format == TilePayloadFormat::Mvt {
            validate_tile_compression_level(config.tile_compression, config.compression_level)?;
        }
        let window = zoom_window(config.min_zoom, config.max_zoom)?;

        let resources = crate::resources::Resources::resolve(config)?;
        let contract = crate::provenance::ContractConfig::new(
            config,
            crate::provenance::OceanContract {
                kind: crate::provenance::OceanContractKind::None,
                runtime_simplification: true,
            },
        );
        let ocean = resolve_ocean(config, contract.tile, window)?;
        let contract = contract.with_ocean(crate::provenance::OceanContract {
            kind: ocean
                .mode()
                .contract_kind(ocean.low_zoom_source(window.first()))?,
            // Always true since the runtime bypass was removed; retained in
            // the serialized comparability contract for older archives.
            runtime_simplification: true,
        });
        Ok(Self {
            window,
            contract,
            ocean,
            resources,
            pbf_path: config.pbf_path.clone(),
            output_path: config.output_path.clone(),
            tmp_dir: config.tmp_dir.clone(),
            skip_to: config.skip_to,
            in_memory: config.in_memory,
            compress_sort_chunks: config.compress_sort_chunks,
            force_sorted: config.force_sorted,
            allow_unsafe_flat_index: config.allow_unsafe_flat_index,
            locations_on_ways: config.locations_on_ways,
        })
    }
}

/// The PBF generation retained from admission through archive publication.
#[derive(Clone)]
struct PbfInput {
    pin: PinnedInput,
    host: Arc<Host>,
}

impl PbfInput {
    fn open(path: &Path) -> Result<Self, PipelineError> {
        // The first open is blocking. In particular, opening a FIFO waits
        // for a writer before the pin can reject it as a non-regular file.
        let opened = File::open(path)
            .map_err(|e| PipelineError::io(format!("failed to open PBF {}", path.display()), e))?;
        Self::pin_open_file(path, &opened)
    }

    fn pin_open_file(path: &Path, opened: &File) -> Result<Self, PipelineError> {
        let host = Arc::new(Host {
            diagnostics: Diagnostics::discard(),
            process: Arc::new(NoProcessActions),
            resources: Arc::new(MachineProbe),
            // pbfhogg still advises sequential readahead on buffered opens.
            page_cache: PageCachePolicy::Keep,
            executor: Executor::Ambient,
            invocation: Invocation::new(),
        });
        let pin = PinnedInput::pin(path, &host).map_err(|e| {
            if let pbfhogg::ErrorKind::Io(error) = e.kind()
                && let Some(errno) = error.raw_os_error()
            {
                PipelineError::io(
                    format!("failed to pin PBF {}", path.display()),
                    std::io::Error::from_raw_os_error(errno),
                )
            } else {
                PipelineError::failed("failed to pin PBF").with_cause(e)
            }
        })?;
        // Both descriptors stay open during the comparison, so a pathname
        // replacement between the blocking open and pinning is refused.
        let first = opened
            .metadata()
            .map_err(|e| PipelineError::io("failed to stat open PBF", e))?;
        let pinned = pin
            .metadata()
            .map_err(|e| PipelineError::failed("failed to stat pinned PBF").with_cause(e))?;
        if (first.dev(), first.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(PipelineError::input(format!(
                "input PBF {} was replaced while pinning it",
                path.display()
            )));
        }
        Ok(Self { pin, host })
    }

    fn reader(&self) -> pbfhogg::Result<ElementReader<FileReader>> {
        ElementReader::open_with(&self.pin, false, &self.host)
    }
}

/// An admitted entry point. Resumed starts carry the input and checkpoints
/// they validated before entering the phase sequence.
enum Start {
    Full,
    ResumeOcean(ResumeInput),
    ResumeSort(ResumeInput),
    ResumeAssemble(ResumeInput),
}

struct ResumeInput {
    checkpoint: checkpoint::Resume,
    identity: InputIdentity,
}

enum PhaseMarker {
    Start(Phase),
    End(Phase),
}

impl PhaseMarker {
    fn emit(self) {
        match self {
            Self::Start(phase) => phase.start(),
            Self::End(phase) => phase.end(),
        }
    }
}

// Pair every entered phase even when it returns an error. END closes the
// interval in the failed run's sidecar. The run result reports success.
struct PhaseSpan<'a> {
    phase: Phase,
    emit: &'a dyn Fn(PhaseMarker),
}

impl<'a> PhaseSpan<'a> {
    fn enter(phase: Phase, emit: &'a dyn Fn(PhaseMarker)) -> Self {
        emit(PhaseMarker::Start(phase));
        Self { phase, emit }
    }
}

impl Drop for PhaseSpan<'_> {
    fn drop(&mut self) {
        (self.emit)(PhaseMarker::End(self.phase));
    }
}

impl Start {
    fn admit(config: &RunPlan, input: &PbfInput) -> Result<Self, PipelineError> {
        let Some(skip) = config.skip_to else {
            return Ok(Self::Full);
        };
        // Phase12 checks this on full runs; a resume must honor the same
        // explicit header assertion before reusing any chunks.
        if config.locations_on_ways {
            let reader = input
                .reader()
                .map_err(|error| PipelineError::failed("failed to open PBF").with_cause(error))?;
            phase12::resolve_locations_on_ways(true, reader.header().has_locations_on_ways())?;
        }
        // A resume hashes up front to validate the chunks before using them.
        let identity = crate::provenance::hash_input(&input.pin)
            .map_err(|e| PipelineError::io("could not read input PBF", e))?;
        let checkpoint = checkpoint::admit(
            &config.tmp_dir,
            skip,
            &checkpoint::RunIdentity {
                input_xxh3_128: identity.xxh3_128,
                producer_config: config.contract.producer.json(),
                sort_chunk_compression: config.compress_sort_chunks,
                ocean: config.ocean.chunks(),
            },
        )?;
        let resume = ResumeInput {
            checkpoint,
            identity,
        };
        Ok(match skip {
            SkipTo::Ocean => Self::ResumeOcean(resume),
            SkipTo::Sort => Self::ResumeSort(resume),
            SkipTo::Assemble => Self::ResumeAssemble(resume),
        })
    }

    fn phase_span<'a>(&self, phase: Phase, emit: &'a dyn Fn(PhaseMarker)) -> Option<PhaseSpan<'a>> {
        let runs = match self {
            Self::Full => true,
            Self::ResumeOcean(_) => matches!(phase, Phase::Ocean | Phase::Sort | Phase::Assemble),
            Self::ResumeSort(_) => matches!(phase, Phase::Sort | Phase::Assemble),
            Self::ResumeAssemble(_) => matches!(phase, Phase::Assemble),
        };
        runs.then(|| PhaseSpan::enter(phase, emit))
    }
}

struct PbfSource {
    bounds: MercBbox,
    identity: InputIdentity,
    effective: Effective,
}

impl ResumeInput {
    fn pbf_source(&self) -> PbfSource {
        PbfSource {
            bounds: self.checkpoint.pbf.bounds(),
            identity: self.identity,
            effective: self.checkpoint.pbf.effective,
        }
    }
}

struct Phase12Report {
    stats: Phase12Stats,
    peak_rss: Option<u64>,
}

fn process_pbf(
    config: &RunPlan,
    input: &PbfInput,
    phase_span: Option<PhaseSpan<'_>>,
) -> Result<(PbfSource, Phase12Report, sort::SortWriter<FeatureOrder>), PipelineError> {
    // The cleanup must succeed: a partial one could leave an earlier run's
    // records beside the chunks this run writes, so a later resume would
    // read them as describing those chunks.
    match std::fs::remove_dir_all(&config.tmp_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(PipelineError::io(
                format!(
                    "could not clear tmp dir {} before a full run",
                    config.tmp_dir.display()
                ),
                error,
            ));
        }
    }
    std::fs::create_dir_all(&config.tmp_dir)?; // io::Error message is sufficient context.

    // A full run overlaps the hash with phase12, which reads the file far
    // slower. Hashing serially after phase12 took ~15s on the 19 GB
    // north-america input because the head had already left page cache.
    let input_hash = crate::provenance::BackgroundHash::spawn_pinned(&input.pin);
    let phase12_start = Instant::now();
    let (mut sw, bounds, stats) =
        phase12::phase_read_and_process(config, &config.resources, input)?;
    let phase12_elapsed = phase12_start.elapsed();
    drop(phase_span);
    emit_counter(
        "phase12_ms",
        i64::try_from(phase12_elapsed.as_millis()).unwrap_or(i64::MAX),
    );
    let peak_rss = peak_rss_kb();
    {
        let _wait = wait_span(&WAIT.sort_flush);
        sw.flush()?; // Flush buffer so chunk_count() is accurate for checkpoint.
    }
    emit_allocator_boundary("phase12_end");
    // Any wait recorded here means the hash did not finish during phase12.
    let identity = {
        let _wait = wait_span(&WAIT.input_hash_join);
        input_hash
            .join()
            .map_err(|e| PipelineError::io("could not read input PBF", e))?
    };
    let effective = stats.effective;
    checkpoint::PbfCheckpoint::new(
        &bounds,
        sw.chunk_count(),
        identity.xxh3_128,
        config.contract.producer.json(),
        config.compress_sort_chunks,
        effective,
    )
    .save(&config.tmp_dir)?;
    let pbf = PbfSource {
        bounds,
        identity,
        effective,
    };
    Ok((pbf, Phase12Report { stats, peak_rss }, sw))
}

struct OceanReport {
    elapsed: Duration,
    features: u64,
    peak_rss: Option<u64>,
    /// Both passes' full fills, which assembly serves instead of records.
    fills: crate::ocean::fills::FillSpans,
}

fn process_ocean(
    ocean: &ResolvedOcean,
    window: ZoomRange,
    data_bounds: &MercBbox,
    band: &OceanBand,
    sort_writer: &mut sort::SortWriter<FeatureOrder>,
    spill_lanes: usize,
) -> Result<Option<OceanReport>, PipelineError> {
    // Only the artifact-served run leaves tiles to someone else.
    let producer_band = matches!(ocean, ResolvedOcean::Artifact { .. }).then_some(band);
    // The plan fixes the passes: z0-z7 from the simplified file when one
    // is named and from the full file otherwise, z8-z14 from the full
    // file. The window only decides what each pass emits.
    let Some(inputs) = ocean.inputs() else {
        return Ok(None);
    };
    let ocean_start = Instant::now();
    eprintln!("--- Ocean shapefile ---");
    let mut passes = Vec::new();
    for pass in crate::ocean::OceanPass::ALL {
        let Some(window) = pass.emission(window) else {
            continue;
        };
        let source = inputs.source(pass);
        eprintln!(
            "  {pass:?} pass (z{}-z{}) from {}",
            window.zooms().first(),
            window.zooms().last(),
            source.files().shp().display()
        );
        passes.push(crate::ocean::OceanPassInput { source, window });
    }
    let mut ocean_features: u64 = 0;
    let mut fills = crate::ocean::fills::FillSpans::default();
    for (features, pass_fills) in crate::ocean::process_ocean_passes(
        &passes,
        data_bounds,
        sort_writer,
        producer_band,
        spill_lanes,
    )? {
        ocean_features += features;
        fills = fills.merge(pass_fills);
    }

    let elapsed = ocean_start.elapsed();
    eprintln!("  {ocean_features} features in {elapsed:.2?}");
    Ok(Some(OceanReport {
        elapsed,
        features: ocean_features,
        peak_rss: peak_rss_kb(),
        fills,
    }))
}

/// # Errors
///
/// Returns [`PipelineError`], whose [`ErrorKind`] says whether the request
/// was invalid, the input or resume state or ocean artifact was refused, the
/// OS reported an I/O failure, or the failure is unclassified.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
#[hotpath::measure]
pub fn run(config: &TilegenConfig) -> Result<(), PipelineError> {
    run_inner(config).map_err(|error| error.chunk_context(config.skip_to.is_some()))
}

#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
fn run_inner(config: &TilegenConfig) -> Result<(), PipelineError> {
    crate::telemetry::reset_run_counters();
    crate::ocean::reset_ocean_counters();
    sort::reset_sort_counters();
    let mut config = RunPlan::resolve(config)?;
    let window = config.window;
    let resources = &config.resources;
    resources.emit();
    let total_start = Instant::now();
    let skip = config.skip_to;
    let ocean = &config.ocean;
    let ocean_mode = ocean.mode();
    let low_zoom_source = ocean.low_zoom_source(window.first());
    let input = PbfInput::open(&config.pbf_path)?;
    let start = Start::admit(&config, &input)?;
    let emit_marker = PhaseMarker::emit;
    emit_allocator_boundary("run_start");

    eprintln!(
        "=== Tilegen: {} \u{2192} {}",
        config.pbf_path.display(),
        config.output_path.display()
    );
    eprintln!("    Zoom range: z{}-z{}", window.first(), window.last());
    eprintln!("    Tmp dir:    {}", config.tmp_dir.display());
    eprintln!("    Tile contract: {:?}", config.contract.tile);
    if (config.contract.producer.simplify_factor() - 1.0).abs() > f64::EPSILON {
        eprintln!(
            "    Polygon simplify factor: {:.2}",
            config.contract.producer.simplify_factor()
        );
    }
    if let Some(s) = skip {
        eprintln!("    Skip to:    {s:?}");
    }

    // --- Phase 1+2: PBF read + feature processing ---
    let (pbf, phase12, mut sort_writer, resumed_sort_chunks) = match &start {
        Start::Full => {
            let span = start.phase_span(Phase::Phase12, &emit_marker);
            emit_allocator_boundary("phase12_start");
            let (pbf, report, writer) = process_pbf(&config, &input, span)?;
            (pbf, Some(report), Some(writer), None)
        }
        Start::ResumeOcean(resume) => {
            // Keep the PBF chunks and rebuild the ocean. Clear completion
            // first so a failed ocean pass cannot leave a resumable set.
            let pbf_chunks = resume.checkpoint.pbf.chunks;
            eprintln!("--- Skipping PBF phase ({pbf_chunks} chunks from checkpoint) ---");
            checkpoint::ChunkCompletion::clear(&config.tmp_dir)?;
            let writer = sort::SortWriter::<FeatureOrder>::resume(
                &config.tmp_dir.join(SORT_CHUNKS_DIR),
                resources.sort_chunk,
                pbf_chunks,
                config.compress_sort_chunks,
            )?;
            (resume.pbf_source(), None, Some(writer), None)
        }
        Start::ResumeSort(resume) | Start::ResumeAssemble(resume) => {
            if matches!(&start, Start::ResumeSort(_)) {
                eprintln!("--- Skipping to sort (using existing chunks) ---");
            } else {
                eprintln!("--- Skipping to assemble (using existing chunks) ---");
            }
            let pbf = resume.pbf_source();
            let chunks = resume.checkpoint.completion.as_ref().map(|c| c.chunks);
            (pbf, None, None, chunks)
        }
    };

    let (ocean_band, mut ocean_report) = if let Some(ref mut writer) = sort_writer {
        let band = OceanBand::for_bounds(&pbf.bounds);
        // Bench setup uses this boundary to stop after the PBF checkpoint,
        // including when there are no ocean inputs.
        let span = start.phase_span(Phase::Ocean, &emit_marker);
        emit_allocator_boundary("ocean_start");
        let report = process_ocean(ocean, window, &pbf.bounds, &band, writer, resources.threads)?;
        drop(span);
        emit_allocator_boundary("ocean_end");
        crate::ocean::emit_ocean_counters();
        (Some(band), report)
    } else {
        (None, None)
    };

    if let Some(ref report) = ocean_report {
        emit_counter(
            "ocean_ms",
            i64::try_from(report.elapsed.as_millis()).unwrap_or(i64::MAX),
        );
        emit_counter(
            "ocean_features",
            i64::try_from(report.features).unwrap_or(i64::MAX),
        );
    }

    // --- Phase 3: Sort ---
    let sort_span = start.phase_span(Phase::Sort, &emit_marker);
    let time_sort = sort_span.is_some();
    if time_sort {
        emit_allocator_boundary("sort_start");
    }
    // Flush any trailing buffer so chunk_count() reflects all chunks on disk,
    // then save the completion count for later resumes.
    if let Some(ref mut sw) = sort_writer {
        let _wait = wait_span(&WAIT.sort_flush);
        sw.flush()?;
    }
    let sort_chunks = sort_writer
        .as_ref()
        .map(sort::SortWriter::<FeatureOrder>::chunk_count);
    // The full fills this run produced. A resume past the ocean reads them
    // back below, once the chunk set itself has been validated.
    let mut fills = ocean_report
        .as_mut()
        .map(|report| std::mem::take(&mut report.fills))
        .unwrap_or_default();
    if let Some(count) = sort_chunks {
        let fill_record = checkpoint::FillSpansRecord::save(&config.tmp_dir, &fills)?;
        checkpoint::ChunkCompletion::new(count, ocean.chunks(), fill_record)
            .save(&config.tmp_dir)?;
    }
    let expected_sort_chunks = sort_chunks.or(resumed_sort_chunks);
    let phase3_start = time_sort.then(Instant::now);
    if time_sort {
        eprintln!("--- Sort ---");
    }
    // An assemble resume still opens the checkpointed chunk readers as
    // preparation for assembly. Its sort span is absent.
    let mut sort_reader = if let Some(sw) = sort_writer {
        let _wait = wait_span(&WAIT.sort_finish);
        sw.finish()?
    } else {
        let _wait = wait_span(&WAIT.sort_open);
        sort::SortReader::<FeatureOrder>::from_dir(
            &config.tmp_dir.join(SORT_CHUNKS_DIR),
            expected_sort_chunks,
            config.compress_sort_chunks,
        )?
    };
    if let Start::ResumeSort(resume) | Start::ResumeAssemble(resume) = &start {
        fills = resume
            .checkpoint
            .completion
            .as_ref()
            .ok_or_else(|| {
                PipelineError::internal("a post-ocean resume without its completion record")
            })?
            .fill_spans
            .load(&config.tmp_dir)?;
    }
    let phase3_elapsed = phase3_start.map(|start| start.elapsed());
    let sort_rss = sort_span.and_then(|span| {
        let rss = peak_rss_kb();
        drop(span);
        emit_allocator_boundary("sort_end");
        rss
    });

    // The band the ocean phase produced under, or on a resume past it the
    // same function of the same checkpoint bounds.
    let ocean_band = ocean_band.unwrap_or_else(|| OceanBand::for_bounds(&pbf.bounds));
    // Every start uses the artifact already admitted by resolve_ocean.
    let active_ocean_artifact = match std::mem::replace(&mut config.ocean, ResolvedOcean::None) {
        ResolvedOcean::Artifact { artifact, .. } => {
            let tiles = artifact.into_tiles(ocean_band)?;
            eprintln!(
                "  Ocean artifact active: {} runs retained",
                tiles.run_count()
            );
            Some(std::sync::Arc::new(tiles))
        }
        ResolvedOcean::None | ResolvedOcean::Computed { .. } => None,
    };

    // --- Phase 4: Tile assembly + PMTiles write ---
    let assemble_span = start.phase_span(Phase::Assemble, &emit_marker);
    emit_allocator_boundary("assemble_start");
    let phase4_start = Instant::now();
    eprintln!("--- Tile assembly ---");
    let assembly = assemble::phase_assemble_with_ocean(
        &mut sort_reader,
        assemble::AssembleSpec::tileset_pinned(
            &config,
            input,
            pbf.bounds,
            active_ocean_artifact,
            assemble::TilesetProvenance {
                input_identity: pbf.identity,
                effective: Some(pbf.effective),
                resumed_from: skip,
                ocean_mode: ocean_mode.clone(),
                low_zoom_source,
            },
        )?
        .with_fills(fills),
        resources,
    )?;
    // Drop the reader so every chunk reader flushes its byte tally before we
    // emit the merge counters.
    drop(sort_reader);
    sort::emit_sort_counters();
    let phase4_elapsed = phase4_start.elapsed();
    drop(assemble_span);
    emit_allocator_boundary("assemble_end");
    emit_counter(
        "assemble_ms",
        i64::try_from(phase4_elapsed.as_millis()).unwrap_or(i64::MAX),
    );
    emit_counter(
        "tiles",
        i64::try_from(assembly.tiles_written).unwrap_or(i64::MAX),
    );
    emit_counter(
        "unique_tiles",
        i64::try_from(assembly.unique_tiles).unwrap_or(i64::MAX),
    );
    emit_counter(
        "features",
        i64::try_from(assembly.features_read).unwrap_or(i64::MAX),
    );
    let assemble_rss = peak_rss_kb();

    let total = total_start.elapsed();
    emit_allocator_boundary("run_end");

    emit_counter(
        "total_ms",
        i64::try_from(total.as_millis()).unwrap_or(i64::MAX),
    );
    emit_run_counters();
    // Record the run's tile encoding config as enum-int counters. Counters are
    // i64-only, so these categorical settings would otherwise be unrecorded in
    // the sidecar; they are only otherwise recoverable from cli_args, and then
    // only when the flags were passed explicitly rather than left at defaults.
    emit_counter(
        "tile_format",
        match config.contract.tile {
            TileContract::Mvt { .. } => 0,
            TileContract::Mlt => 1,
        },
    );
    emit_counter(
        "tile_compression",
        config.contract.tile.compression_counter(),
    );
    if let Some(p3) = phase3_elapsed {
        emit_counter(
            "phase3_ms",
            i64::try_from(p3.as_millis()).unwrap_or(i64::MAX),
        );
    }
    if let Ok(meta) = std::fs::metadata(&config.output_path) {
        emit_counter_u64("output_bytes", meta.len());
    }
    // Keep the phase12 groups interleaved with sort and RSS as in the
    // sidecar stream consumed by brokkr.
    if let Some(ref report) = phase12 {
        report.stats.emit_node_store_counters();
    }
    if let Some(n) = sort_chunks {
        emit_counter_usize("sort_chunks", n);
    }
    if let Some(ref report) = phase12 {
        report.stats.emit_counters();
    }
    let phase12_rss = phase12.as_ref().and_then(|report| report.peak_rss);
    let ocean_rss = ocean_report.as_ref().and_then(|report| report.peak_rss);
    if let Some(kb) = phase12_rss {
        emit_counter_u64("phase12_rss_kb", kb);
    }
    if let Some(kb) = ocean_rss {
        emit_counter_u64("ocean_rss_kb", kb);
    }
    if let Some(kb) = sort_rss {
        emit_counter_u64("sort_rss_kb", kb);
    }
    if let Some(kb) = assemble_rss {
        emit_counter_u64("assemble_rss_kb", kb);
    }
    let peak_rss = [phase12_rss, ocean_rss, sort_rss, assemble_rss]
        .iter()
        .filter_map(|v| *v)
        .max();
    if let Some(kb) = peak_rss {
        emit_counter_u64("peak_rss_kb", kb);
    }
    if let Some(ref report) = phase12 {
        report.stats.emit_resource_counters();
    }
    assembly.emit_diagnostics();
    crate::telemetry::emit_fifo_drops();
    Ok(())
}

#[cfg(test)]
mod phase_marker_tests {
    use std::cell::RefCell;

    use super::{
        Effective, InputIdentity, MercBbox, Phase, PhaseMarker, ResumeInput, Start, checkpoint,
        sort,
    };
    use crate::provenance::{CoordinateSource, MembershipSource, PinScope};

    fn resume_input(completion: Option<checkpoint::ChunkCompletion>) -> ResumeInput {
        let identity = InputIdentity {
            xxh3_128: crate::ocean::Xxh128::default(),
            bytes: 0,
        };
        let pbf = checkpoint::PbfCheckpoint::new(
            &MercBbox {
                min_x: 0.5,
                min_y: 0.5,
                max_x: 0.5,
                max_y: 0.5,
            },
            0,
            identity.xxh3_128,
            serde_json::Value::Null,
            sort::ChunkCompression::None,
            Effective {
                coordinate_source: CoordinateSource::NodeStore,
                way_members: MembershipSource::RelationScan,
                shared_node_pins: PinScope::BlockLocal,
            },
        );
        ResumeInput {
            checkpoint: checkpoint::Resume { pbf, completion },
            identity,
        }
    }

    fn capture(run: impl FnOnce(&dyn Fn(PhaseMarker))) -> Vec<String> {
        let markers = RefCell::new(Vec::new());
        run(&|marker| {
            let (phase, suffix) = match marker {
                PhaseMarker::Start(phase) => (phase, "START"),
                PhaseMarker::End(phase) => (phase, "END"),
            };
            let name = match phase {
                Phase::Phase12 => "PHASE12",
                Phase::Ocean => "OCEAN",
                Phase::Sort => "SORT",
                Phase::Assemble => "ASSEMBLE",
            };
            markers.borrow_mut().push(format!("{name}_{suffix}"));
        });
        markers.into_inner()
    }

    fn sequence(start: &Start) -> Vec<String> {
        capture(|emit| {
            for phase in [Phase::Phase12, Phase::Ocean, Phase::Sort, Phase::Assemble] {
                drop(start.phase_span(phase, emit));
            }
        })
    }

    #[test]
    fn full_marks_all_phases() {
        assert_eq!(
            sequence(&Start::Full),
            [
                "PHASE12_START",
                "PHASE12_END",
                "OCEAN_START",
                "OCEAN_END",
                "SORT_START",
                "SORT_END",
                "ASSEMBLE_START",
                "ASSEMBLE_END",
            ],
        );
    }

    #[test]
    fn ocean_resume_marks_ocean_sort_and_assemble() {
        assert_eq!(
            sequence(&Start::ResumeOcean(resume_input(None))),
            [
                "OCEAN_START",
                "OCEAN_END",
                "SORT_START",
                "SORT_END",
                "ASSEMBLE_START",
                "ASSEMBLE_END",
            ],
        );
    }

    #[test]
    fn sort_resume_marks_sort_and_assemble() {
        let completion = checkpoint::ChunkCompletion::new(
            0,
            checkpoint::OceanChunks::None,
            checkpoint::FillSpansRecord::none(),
        );
        assert_eq!(
            sequence(&Start::ResumeSort(resume_input(Some(completion)))),
            ["SORT_START", "SORT_END", "ASSEMBLE_START", "ASSEMBLE_END"],
        );
    }

    #[test]
    fn assemble_resume_marks_assemble() {
        let completion = checkpoint::ChunkCompletion::new(
            0,
            checkpoint::OceanChunks::None,
            checkpoint::FillSpansRecord::none(),
        );
        assert_eq!(
            sequence(&Start::ResumeAssemble(resume_input(Some(completion)))),
            ["ASSEMBLE_START", "ASSEMBLE_END"],
        );
    }

    #[test]
    fn phase_is_paired_on_error() {
        let markers = capture(|emit| {
            let fail = || {
                let _span = Start::Full.phase_span(Phase::Ocean, emit);
                Err::<(), _>("ocean failed")
            };
            assert_eq!(fail(), Err("ocean failed"));
        });
        assert_eq!(markers, ["OCEAN_START", "OCEAN_END"]);
    }
}

#[cfg(test)]
mod tests;
