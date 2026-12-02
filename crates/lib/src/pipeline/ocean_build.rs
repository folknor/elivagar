//! Builds the world-ocean artifact from the ocean passes, external sort and
//! partitioned assembly. This driver lives beside [`super::run()`] so the
//! ocean producer can remain independent of assembly.

use super::{
    PhaseMarker, PhaseSpan, PipelineError, SORT_CHUNKS_DIR, assemble, validate_compression_level,
};
use crate::geometry::projection::MercBbox;
use crate::resources::ResourceRequest;
use crate::sort::{self, FeatureOrder};
use crate::telemetry::Phase;
use crate::tiling::ZoomRange;
use std::path::Path;

/// Build the durable world-ocean artifact without opening an OSM PBF. It uses
/// the normal ocean, external-sort, and partitioned assembly path so artifact
/// bytes obey the same encoding and compression rules as runtime ocean tiles.
#[allow(clippy::too_many_lines)]
pub fn ocean_build(
    full_shapefile: &Path,
    simplified_shapefile: Option<&Path>,
    output_path: &Path,
    tmp_dir: &Path,
    compression_level: u32,
    threads: std::num::NonZeroUsize,
) -> Result<(), PipelineError> {
    validate_compression_level(compression_level)?;
    crate::telemetry::reset_run_counters();
    crate::ocean::reset_ocean_counters();
    sort::reset_sort_counters();
    let plan = crate::ocean::OceanPlan::new(Some(full_shapefile), simplified_shapefile, None)
        .map_err(PipelineError::config)?
        .ok_or_else(|| PipelineError::config("ocean-build needs a full-resolution shapefile"))?;
    // Fail on missing inputs before retaining the active artifact. The key
    // itself is assembled from the buffers consumed by the passes below.
    for pass in crate::ocean::OceanPass::ALL {
        let files = plan.source(pass);
        drop(std::fs::File::open(files.shp())?);
        drop(std::fs::File::open(files.shx())?);
    }
    crate::ocean::retention::retain_outgoing_ocean_artifact(output_path)?;
    drop(std::fs::remove_dir_all(tmp_dir));
    let chunks_dir = tmp_dir.join(SORT_CHUNKS_DIR);
    let mut writer = sort::SortWriter::<FeatureOrder>::new(
        &chunks_dir,
        crate::resources::DEFAULT_SORT_BUDGET,
        sort::ChunkCompression::None,
    )?;
    let world = MercBbox {
        min_x: 0.0,
        min_y: 0.0,
        max_x: 1.0,
        max_y: 1.0,
    };
    // The same passes a run executes, over the artifact's whole zoom range.
    let artifact_zooms = ZoomRange::new(
        crate::ocean::artifact::ARTIFACT_MIN_ZOOM,
        crate::ocean::artifact::ARTIFACT_MAX_ZOOM,
    )
    .expect("the artifact zoom contract is a profile range");
    let ocean_span = PhaseSpan::enter(Phase::Ocean, &PhaseMarker::emit);
    let mut pass_hashes = Vec::with_capacity(crate::ocean::OceanPass::ALL.len());
    let mut fills = crate::ocean::fills::FillSpans::default();
    for pass in crate::ocean::OceanPass::ALL {
        let window = pass.emission(artifact_zooms).ok_or_else(|| {
            PipelineError::internal(format!("artifact zoom range misses the {pass:?} pass"))
        })?;
        let (_, hashes, pass_fills) = crate::ocean::process_ocean_shapefile_with_hashes(
            plan.source(pass).shp(),
            &world,
            window,
            &mut writer,
            threads.get(),
        )?;
        pass_hashes.push(hashes);
        fills = fills.merge(pass_fills);
    }
    let [low_hashes, full_hashes] = pass_hashes[..] else {
        return Err(PipelineError::internal(
            "ocean-build ran an unexpected number of passes",
        ));
    };
    if !plan.has_simplified() && low_hashes != full_hashes {
        // Two observations of one input disagree; nothing shows which is
        // wrong, so this stays unclassified.
        return Err(PipelineError::failed(
            "full ocean shapefile changed between low and high zoom passes",
        ));
    }
    let source = crate::ocean::OceanSourceKey::from_hashes(
        full_hashes,
        plan.has_simplified().then_some(low_hashes),
        crate::ocean::artifact::ARTIFACT_MIN_ZOOM,
        crate::ocean::artifact::ARTIFACT_MAX_ZOOM,
    );
    let key = crate::ocean::OceanArtifactKey {
        source,
        compression_level,
    };
    drop(ocean_span);

    let sort_span = PhaseSpan::enter(Phase::Sort, &PhaseMarker::emit);
    writer.flush()?;
    let mut reader = writer.finish()?;
    drop(sort_span);
    // Every budget at its default; the builder has no run config to ask.
    let resources = crate::resources::Resources::resolve_request(&ResourceRequest {
        threads,
        way_inflight: None,
        sort_chunk: None,
        dedup_cap: None,
    })?;
    resources.emit();
    // The durable artifact has no input PBF. Its top-level ocean_artifact key
    // identifies its shapefile sources and policy without changing the wire
    // metadata consumed by brokkr and OceanTiles::open. Assembly counts the
    // expected absence of run-shaped provenance without opening a PBF.
    let spec = assemble::AssembleSpec::ocean_artifact(key, output_path)?.with_fills(fills);
    let assemble_span = PhaseSpan::enter(Phase::Assemble, &PhaseMarker::emit);
    let _ = assemble::phase_assemble_with_ocean(&mut reader, spec, &resources)?;
    drop(assemble_span);
    // Same end-of-run drains as a run, so the bench sidecar carries the ocean
    // input, ring-cap and rect-cut route totals of the world build.
    crate::ocean::emit_ocean_counters();
    crate::telemetry::emit_run_counters();
    crate::telemetry::emit_fifo_drops();
    Ok(())
}
