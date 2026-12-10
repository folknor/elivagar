//! Shortbread vector tile generator.
//!
//! Elivagar reads OpenStreetMap PBF files and produces
//! [PMTiles v3](https://github.com/protomaps/PMTiles) archives with the
//! [Shortbread](https://shortbread-tiles.org/) schema (26 layers).
//!
//! Output depends on the source alone, not on the host C library: every
//! transcendental goes through `geometry::math`. Test code may use std's
//! host-libm methods to build fixtures and reference values.
//!
//! # Usage
//!
//! The primary entry point is [`run()`], which takes a [`TilegenConfig`] and
//! drives the full pipeline:
//!
//! ```no_run
//! let config = elivagar::TilegenConfig {
//!     pbf_path: "input.osm.pbf".into(),
//!     output_path: "output.pmtiles".into(),
//!     tmp_dir: "data/tilegen_tmp".into(),
//!     profile: elivagar::shortbread::Profile::Shortbread1_0,
//!     min_zoom: 0,
//!     max_zoom: elivagar::tiling::MAX_ZOOM,
//!     ocean: None,
//!     skip_to: None,
//!     in_memory: false,
//!     compression_level: 6,
//!     force_sorted: false,
//!     allow_unsafe_flat_index: false,
//!     threads: elivagar::resources::default_threads(),
//!     way_inflight_budget: None,
//!     dedup_cap: None,
//!     sort_chunk_size: None,
//!     locations_on_ways: false,
//!     tile_format: elivagar::TilePayloadFormat::Mvt,
//!     tile_compression: elivagar::TileCompression::Gzip,
//!     compress_sort_chunks: elivagar::sort::ChunkCompression::None,
//!     fanout_caps: elivagar::FanoutCaps::default(),
//!     polygon_simplify_factor: elivagar::SimplifyFactor::default(),
//! };
//! elivagar::run(&config).expect("pipeline failed");
//! ```
//!
//! For CLI runs, `TilegenConfig::threads` also sets the Rayon pool size. Phase12
//! derives the pbfhogg decode worker count from it, along with other worker
//! counts and in-flight ceilings, so it is not a process-wide thread cap.
//!
//! # Archive and corpus APIs
//!
//! The [`archive`] module is also public for standalone use: the one reader
//! ([`archive::Archive`]), the header codec, and the writer
//! ([`archive::PmtilesWriter`]), which writes clustered PMTiles v3 archives
//! with Hilbert-ordered tile IDs and content deduplication. `elivagar-corpus`
//! uses these APIs and [`tile_detail`] to read, write and decode archives.
//! It reads the [`provenance`] contract from archive metadata and owns the
//! canonicalization, digest and comparison policy.
//!
//! # Module map
//!
//! - `pipeline` drives PBF processing, ocean emission, sort and assembly.
//!   [`SkipTo`] selects a checkpoint to resume from, and [`ocean_build()`]
//!   builds the world-ocean artifact.
//! - [`shortbread`] defines the profile. `geometry`, `multipolygon` and
//!   `ocean` build its geometry. [`node_index`] and `way_index` supply OSM
//!   coordinates and way geometry.
//! - [`tiling`] owns tile IDs and zoom ranges, [`resources`] sizes the work,
//!   and [`sort`] orders feature records encoded by `wire_format`.
//! - `tile_model` supplies the shared representation and geometry command
//!   codec used by `mvt` and the feature-gated `mlt` encoder.
//! - [`inspect`], [`verify`], [`diag`] and [`svg`] expose archive inspection,
//!   validation, tile diagnostics and previews.

// Fixture shapes and reference formulas in tests may use host libm.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

extern crate alloc;

mod config;
pub use config::{FanoutCaps, OceanInputs, SimplifyFactor};
pub mod archive;
mod decode_error;
pub mod diag;
pub(crate) mod emit;
pub(crate) mod geometry;
pub mod inspect;
#[cfg(feature = "mlt")]
pub(crate) mod mlt;
pub(crate) mod mvt;
pub mod node_index;
pub(crate) mod ocean;
mod pipeline;
pub(crate) use shortbread::pois;
pub mod provenance;
pub mod resources;
pub mod shortbread;
pub mod sort;
pub mod svg;
pub(crate) mod telemetry;
#[cfg(test)]
pub(crate) mod test_support;
// Every unit test's scratch: `SCRATCH.dir(module_path!(), "name")` is a fresh
// directory under <workspace>/.brokkr/test-scratch, removed when the test
// process exits. A (module, name) pair is claimable once per process.
#[cfg(test)]
brokkr_test_scratch::declare!(pub(crate) SCRATCH, root = "../..");
pub mod tile_detail;
pub(crate) mod tile_model;
pub mod tiling;
pub mod verify;
pub(crate) mod way_index;
pub(crate) mod wire_format;

pub use decode_error::{DecodeError, DecodeErrorKind};
pub use pipeline::TileCompression;
pub use pipeline::TilePayloadFormat;
pub use pipeline::{
    ArtifactRefusal, ErrorKind, KeyMismatch, OceanMode, PipelineError, ResumeRefusal, SkipTo,
    TilegenConfig, ocean_build, run,
};
