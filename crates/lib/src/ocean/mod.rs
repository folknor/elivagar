//! Ocean tile production from split Web Mercator water polygon shapefiles.
//!
//! [`emit`] quantizes source polygons on each pass's base grid and clips
//! them through the shared [`crate::geometry::poly`] pipeline. [`plan`] owns
//! the pass structure, and [`policy`] owns the pyramid settings and artifact
//! policy history. [`shapefile`] reads ESRI Polygon records independently of
//! emission and sorting.
//!
//! [`key`] defines source and artifact identity. [`band`] defines which
//! tiles a run computes when a world artifact is active. [`artifact`] owns
//! admission and directory access, and [`retention`] keeps the outgoing
//! generation. The [`crate::ocean_build()`] driver lives in the pipeline
//! because it also orchestrates assembly.

pub(crate) mod artifact;
pub(crate) mod band;
pub(crate) mod emit;
mod key;
pub(crate) mod plan;
mod policy;
pub(crate) mod retention;
mod shapefile;

pub(crate) use artifact::{OceanArtifact, OceanTiles};
pub(crate) use band::OceanBand;
pub(crate) use emit::{
    emit_ocean_counters, process_ocean_shapefile_checked, process_ocean_shapefile_with_hashes,
    reset_ocean_counters,
};
pub(crate) use key::OceanShapefileHashes;
pub use key::{OceanArtifactKey, OceanSourceKey, ShapefilePair, Xxh128};
pub(crate) use plan::{OceanPass, OceanPlan};
#[cfg(test)]
pub(crate) use policy::OCEAN_DP_TOL_PX;
#[cfg(test)]
pub use policy::OCEAN_POLICY_VERSION;
pub(crate) use policy::OCEAN_VW_AREA_2X;
pub(crate) use shapefile::ShapefileError;
