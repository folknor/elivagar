//! Which ocean passes exist, which shapefile feeds each, and which grid each
//! zoom is constructed on.
//!
//! The answer is fixed, not configured. There are always two passes: the
//! low pass covers z0-z7 on a z7 grid and unions its source pieces before
//! descent, and the high pass covers z8-z14 on a z14 grid and descends per
//! piece. The low pass reads the simplified shapefile when one is named and
//! the full one otherwise, so `z0-z14:<full>` and the `z0-z7` + `z8-z14` pair
//! run the same pass structure. A run's zoom window only truncates emission:
//! each pass still quantizes, roots and descends on its canonical grid from
//! its own first zoom, so a narrowed run holds exactly the ocean tiles a full
//! build holds at those zooms. The world artifact, the extract's band
//! ownership, and the producer all read this one table.

use std::path::{Path, PathBuf};
use std::time::Instant;

use super::shapefile::{OpenedPair, ShapefileSource};
use super::{OceanArtifactKey, OceanShapefileHashes, OceanSourceKey, ShapefilePair};
use crate::geometry::poly::frame::grid::Grid;
use crate::provenance::ActiveLowZoomSource;
use crate::telemetry::BusyCounter;
use crate::tiling::{MAX_ZOOM, ZoomRange};

/// Last zoom of the low pass. The engine splits here and nowhere else.
const LOW_PASS_LAST_ZOOM: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OceanPass {
    Low,
    High,
}

impl OceanPass {
    pub(crate) const ALL: [Self; 2] = [Self::Low, Self::High];

    pub(crate) const fn for_zoom(z: u8) -> Self {
        if z <= LOW_PASS_LAST_ZOOM {
            Self::Low
        } else {
            Self::High
        }
    }

    pub(crate) const fn first_zoom(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::High => LOW_PASS_LAST_ZOOM + 1,
        }
    }

    pub(crate) const fn last_zoom(self) -> u8 {
        match self {
            Self::Low => LOW_PASS_LAST_ZOOM,
            Self::High => MAX_ZOOM,
        }
    }

    pub(super) fn with_grid<C, R>(
        self,
        context: C,
        low: impl FnOnce(Grid<LOW_PASS_LAST_ZOOM>, C) -> R,
        high: impl FnOnce(Grid<MAX_ZOOM>, C) -> R,
    ) -> R {
        match self {
            Self::Low => low(Grid::new(), context),
            Self::High => high(Grid::new(), context),
        }
    }

    /// The zoom whose pixel grid this pass quantizes and descends on.
    #[cfg(test)]
    pub(crate) const fn grid_zoom(self) -> u8 {
        self.last_zoom()
    }

    /// Whether this pass unions its source pieces before descent. The source
    /// shapefiles arrive pre-split into cells comparable to low-zoom tile
    /// sizes, where per-piece descent renders seam wedges; at z8 and deeper
    /// the seam mismatch is sub-pixel and a world-scale union of the full
    /// polygons would dominate `ocean-build`.
    pub(crate) const fn unions(self) -> bool {
        matches!(self, Self::Low)
    }

    /// The zooms this pass constructs and may emit.
    pub(crate) const fn zooms(self) -> ZoomRange {
        match ZoomRange::new(self.first_zoom(), self.last_zoom()) {
            Some(zooms) => zooms,
            None => panic!("ocean pass zooms are a profile range"),
        }
    }

    /// The part of this pass a run window emits, or `None` when the window
    /// misses the pass.
    pub(crate) fn emission(self, window: ZoomRange) -> Option<PassWindow> {
        self.zooms()
            .intersect(window)
            .map(|zooms| PassWindow { pass: self, zooms })
    }
}

/// One pass restricted to the zooms a run emits. Construction still starts at
/// `pass.first_zoom()` on the pass grid; `zooms` only says which of the
/// constructed zooms are written. Built only by [`OceanPass::emission`], so
/// the range always lies inside the pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PassWindow {
    pass: OceanPass,
    zooms: ZoomRange,
}

impl PassWindow {
    pub(crate) const fn pass(self) -> OceanPass {
        self.pass
    }

    pub(crate) const fn zooms(self) -> ZoomRange {
        self.zooms
    }
}

/// The validated ocean inputs of one run.
///
/// The key records the files as the invocation named them, in their roles:
/// `z0-z7:<full> z8-z14:<full>` names the full file as the low-zoom source,
/// so its key carries simplified hashes and its contract reads `simplified`,
/// while `z0-z14:<full>` carries none and reads `full`. The two run identical
/// work, but only in that degenerate same-file case, and collapsing them would
/// change what `simplified_*_xxh128` means in every key already written.
#[derive(Clone, Debug)]
pub(crate) struct OceanPlan {
    full: ShapefilePair,
    simplified: Option<ShapefilePair>,
    artifact: Option<PathBuf>,
}

impl OceanPlan {
    /// `None` when no ocean input is named. A simplified shapefile or an
    /// artifact without the full shapefile is refused: the full file feeds the
    /// high pass and validates the artifact key, so either one alone would
    /// otherwise mean silently no ocean.
    pub(crate) fn new(
        full: Option<&Path>,
        simplified: Option<&Path>,
        artifact: Option<&Path>,
    ) -> Result<Option<Self>, String> {
        let Some(full) = full else {
            if simplified.is_some() {
                return Err(
                    "a simplified ocean shapefile needs the full shapefile, which feeds z8-z14"
                        .to_string(),
                );
            }
            if artifact.is_some() {
                return Err(
                    "ocean artifact requires the full shapefile for key validation".to_string(),
                );
            }
            return Ok(None);
        };
        Ok(Some(Self {
            full: ShapefilePair::from_shp(full),
            simplified: simplified.map(ShapefilePair::from_shp),
            artifact: artifact.map(Path::to_path_buf),
        }))
    }

    pub(crate) fn artifact(&self) -> Option<&Path> {
        self.artifact.as_deref()
    }

    /// Which file serves the low zooms a window emits. A window that emits
    /// no low zoom reports `Full`, as it always has on the wire.
    pub(crate) fn low_zoom_source(&self, min_zoom: u8) -> ActiveLowZoomSource {
        if self.simplified.is_some() && min_zoom <= LOW_PASS_LAST_ZOOM {
            ActiveLowZoomSource::Simplified
        } else {
            ActiveLowZoomSource::Full
        }
    }

    /// Open every named file, then read each distinct pair once. All four
    /// descriptors are open together while roles are compared, so an alias
    /// is the same two files, never a reused inode or a matching path.
    pub(crate) fn capture(&self) -> std::io::Result<OceanInputs> {
        let start = Instant::now();
        let full = OpenedPair::open(&self.full)?;
        let simplified = self.simplified.as_ref().map(OpenedPair::open).transpose()?;
        let simplified = match simplified {
            None => SimplifiedRole::Absent,
            Some(opened) if opened.same_files(&full)? => SimplifiedRole::SameAsFull,
            Some(opened) => SimplifiedRole::Distinct(opened),
        };
        let full = full.capture()?;
        let simplified = match simplified {
            SimplifiedRole::Absent => SimplifiedRole::Absent,
            SimplifiedRole::SameAsFull => SimplifiedRole::SameAsFull,
            SimplifiedRole::Distinct(opened) => SimplifiedRole::Distinct(opened.capture()?),
        };
        BusyCounter::OCEAN_INPUT_SCAN
            .emit(u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX));
        Ok(OceanInputs { full, simplified })
    }
}

/// The simplified role of a plan, as captured.
enum SimplifiedRole<T> {
    Absent,
    /// Named, and the same two files as the full role: read once, and both
    /// roles carry its hashes, as they always have.
    SameAsFull,
    Distinct(T),
}

/// The ocean inputs of one run, each distinct pair scanned once. The run's
/// key is built from these hashes and the passes read these sources, so the
/// key describes exactly the bytes the passes parse. Roles stay distinct in
/// the key even when they share one source.
pub(crate) struct OceanInputs {
    full: ShapefileSource,
    simplified: SimplifiedRole<ShapefileSource>,
}

impl OceanInputs {
    /// The source a pass reads.
    pub(crate) fn source(&self, pass: OceanPass) -> &ShapefileSource {
        match (pass, &self.simplified) {
            (OceanPass::Low, SimplifiedRole::Distinct(simplified)) => simplified,
            _ => &self.full,
        }
    }

    fn simplified_hashes(&self) -> Option<OceanShapefileHashes> {
        match &self.simplified {
            SimplifiedRole::Absent => None,
            SimplifiedRole::SameAsFull => Some(self.full.hashes()),
            SimplifiedRole::Distinct(simplified) => Some(simplified.hashes()),
        }
    }

    /// The computed-ocean identity for a window.
    pub(crate) fn source_key(&self, min_zoom: u8, max_zoom: u8) -> OceanSourceKey {
        OceanSourceKey::from_hashes(
            self.full.hashes(),
            self.simplified_hashes(),
            min_zoom,
            max_zoom,
        )
    }

    /// The key a world artifact built from these inputs carries.
    pub(crate) fn artifact_key(&self, compression_level: u32) -> OceanArtifactKey {
        OceanArtifactKey {
            source: self.source_key(
                super::artifact::ARTIFACT_MIN_ZOOM,
                super::artifact::ARTIFACT_MAX_ZOOM,
            ),
            compression_level,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_partition_the_profile_zooms_at_the_one_split() {
        for z in 0..=MAX_ZOOM {
            let pass = OceanPass::for_zoom(z);
            assert!(pass.first_zoom() <= z && z <= pass.last_zoom());
            assert_eq!(pass.grid_zoom(), pass.last_zoom());
        }
        assert_eq!(OceanPass::Low.last_zoom() + 1, OceanPass::High.first_zoom());
        assert_eq!(OceanPass::Low.first_zoom(), 0);
        assert_eq!(OceanPass::High.last_zoom(), MAX_ZOOM);
    }

    #[test]
    fn emission_truncates_without_moving_construction() {
        let w = |first, last| ZoomRange::new(first, last).expect("test window");
        assert_eq!(OceanPass::Low.emission(w(8, 14)), None);
        assert_eq!(OceanPass::High.emission(w(0, 7)), None);
        let low = OceanPass::Low.emission(w(3, 5)).expect("low window");
        assert_eq!((low.zooms().first(), low.zooms().last()), (3, 5));
        assert_eq!(low.pass.grid_zoom(), 7);
        let high = OceanPass::High.emission(w(5, 12)).expect("high window");
        assert_eq!((high.zooms().first(), high.zooms().last()), (8, 12));
        assert_eq!(high.pass.grid_zoom(), 14);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn each_distinct_pair_is_captured_once_and_roles_stay_in_the_key() {
        use super::super::shapefile::test_files::{
            write_test_polygon_shapefile, write_test_polygon_with_hole_shapefile,
        };
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "each_distinct_pair_is_captured_once_and_roles_stay_in_the_key",
        );
        let full = dir.join("full.shp");
        let simplified = dir.join("simplified.shp");
        write_test_polygon_shapefile(&full);
        write_test_polygon_with_hole_shapefile(&simplified);
        let capture = |simplified: Option<&Path>| {
            let plan = OceanPlan::new(Some(&full), simplified, None)
                .unwrap()
                .unwrap();
            (plan.low_zoom_source(0), plan.capture().unwrap())
        };
        let same = |a: &ShapefileSource, b: &ShapefileSource| std::ptr::eq(a, b);

        // z0-z14:<full>: one source for both passes, no simplified hashes.
        let (low, inputs) = capture(None);
        assert_eq!(low, ActiveLowZoomSource::Full);
        assert!(same(
            inputs.source(OceanPass::Low),
            inputs.source(OceanPass::High)
        ));
        let key = inputs.source_key(0, 14);
        assert_eq!(key.simplified_shp_xxh128, None);
        assert_eq!(key.simplified_shx_xxh128, None);

        // z0-z7:<full> z8-z14:<full>: still one source, both roles hashed.
        let (low, inputs) = capture(Some(&full));
        assert_eq!(low, ActiveLowZoomSource::Simplified);
        assert!(same(
            inputs.source(OceanPass::Low),
            inputs.source(OceanPass::High)
        ));
        let key = inputs.source_key(0, 14);
        assert_eq!(key.simplified_shp_xxh128, Some(key.full_shp_xxh128));
        assert_eq!(key.simplified_shx_xxh128, Some(key.full_shx_xxh128));

        // Distinct files: the low pass reads the simplified source.
        let (low, inputs) = capture(Some(&simplified));
        assert_eq!(low, ActiveLowZoomSource::Simplified);
        assert!(!same(
            inputs.source(OceanPass::Low),
            inputs.source(OceanPass::High)
        ));
        let key = inputs.source_key(0, 14);
        assert_eq!(
            key.simplified_shp_xxh128,
            Some(super::super::Xxh128::hash_file(&simplified).unwrap().0)
        );
        assert_eq!(
            key.full_shp_xxh128,
            super::super::Xxh128::hash_file(&full).unwrap().0
        );
        assert_eq!(
            inputs.artifact_key(6).source,
            inputs.source_key(
                super::super::artifact::ARTIFACT_MIN_ZOOM,
                super::super::artifact::ARTIFACT_MAX_ZOOM
            )
        );
    }

    #[test]
    fn inputs_without_the_full_shapefile_are_refused() {
        assert!(
            OceanPlan::new(None, None, None)
                .expect("no ocean")
                .is_none()
        );
        assert!(OceanPlan::new(None, Some(Path::new("s.shp")), None).is_err());
        assert!(OceanPlan::new(None, None, Some(Path::new("o.pmtiles"))).is_err());
    }
}
