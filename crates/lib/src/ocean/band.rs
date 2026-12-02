//! Which side serves a tile's ocean when an extract runs against the world
//! artifact: the extract's own computed pass (the boundary band near its data
//! bounds) or the artifact (the interior).
//!
//! World bounds leave the computed band empty. A regional extract touching
//! the antimeridian can still own its edge column.
//!
//! Every reader of that answer goes through [`OceanBand`]: the producer's
//! pyramid traversal filter and record prefilter, assembly's splice decision,
//! and assembly's run-copy ranges, which are [`OceanBand::artifact_tile_rect`]
//! - the exact complement of [`OceanBand::computed_owns`] at one zoom.

use super::plan::OceanPass;
use crate::geometry::poly::frame::{
    Base, SpaceTag,
    grid::{Cell, Grid},
};
use crate::geometry::poly::polygon::Rect;
use crate::geometry::poly::space::TILE_BUFFER_I32;
use crate::geometry::projection::{MercBbox, Point};

/// Ownership bounds snapped inward to the pass's base grid.
#[derive(Clone, Copy, Debug)]
pub(super) struct PassGrid<const G: u8> {
    inner: Rect<Base<G>>,
    world: Rect<Base<G>>,
}

impl<const G: u8> PassGrid<G> {
    fn inward(grid: Grid<G>, bounds: &MercBbox) -> Self {
        let scale = Grid::<G>::SCALE;
        let world = i32::try_from(scale).expect("world grid fits i32");
        Self {
            inner: Rect::new(
                grid.space(),
                merc_ceil(bounds.min_x, scale),
                merc_ceil(bounds.min_y, scale),
                merc_floor(bounds.max_x, scale),
                merc_floor(bounds.max_y, scale),
            ),
            world: Rect::new(grid.space(), 0, 0, world, world),
        }
    }

    fn covers_world(self) -> bool {
        rect_contains(self.inner, self.world)
    }

    fn keeps_edge_column(self, z: u8, tx: u32) -> bool {
        // A regional extract touching the antimeridian has no representable
        // neighbour outside the world. Its edge column stays computed.
        let last = (1_u32 << z) - 1;
        !self.covers_world()
            && ((tx == 0 && self.inner.min_x() == self.world.min_x())
                || (tx == last && self.inner.max_x() == self.world.max_x()))
    }

    /// Within one grid, non-ownership is downward closed because a child's
    /// buffered cell lies inside its parent's.
    pub(super) fn owns(self, cell: Cell<G>) -> bool {
        if self.keeps_edge_column(cell.z(), cell.tx()) {
            return true;
        }
        let buffered = Grid::new().buffered_rect(cell);
        let limit = self.world.max_x();
        let clamp = |v: i32| v.clamp(0, limit);
        let clipped = Rect::new(
            buffered.space(),
            clamp(buffered.min_x()),
            clamp(buffered.min_y()),
            clamp(buffered.max_x()),
            clamp(buffered.max_y()),
        )
        .intersection(self.world);
        !rect_contains(self.inner, clipped)
    }

    fn owns_address(self, z: u8, tx: u32, ty: u32) -> bool {
        if z > G {
            return true;
        }
        let grid = Grid::new();
        if let Some(cell) = grid.cell(z, tx, ty) {
            return self.owns(cell);
        }
        if self.keeps_edge_column(z, tx) {
            return true;
        }
        // Preserve the former world clamp for unminted addresses, including
        // the buffer strip where the first index beyond the world overlaps it.
        let tile_size = grid.tile_size(z);
        let buffer = i64::from(TILE_BUFFER_I32) << grid.shift(z);
        let limit = i64::from(self.world.max_x());
        let clamp = |v: i64| i32::try_from(v.clamp(0, limit)).expect("world grid fits i32");
        let bounds = |index: u32| {
            let start = i64::from(index) * tile_size;
            (clamp(start - buffer), clamp(start + tile_size + buffer))
        };
        let (min_x, max_x) = bounds(tx);
        let (min_y, max_y) = bounds(ty);
        !rect_contains(
            self.inner,
            Rect::new(grid.space(), min_x, min_y, max_x, max_y),
        )
    }

    fn artifact_tile_rect(self, z: u8, side: u32) -> Option<TileRect> {
        let grid = Grid::<G>::new();
        let cell = grid.tile_size(z);
        let buffer = i64::from(TILE_BUFFER_I32) << grid.shift(z);
        let limit = Grid::<G>::SCALE;
        let mut min_x = contained_axis_start(self.inner.min_x(), cell, buffer, side);
        let min_y = contained_axis_start(self.inner.min_y(), cell, buffer, side);
        let mut max_x = contained_axis_end(self.inner.max_x(), cell, buffer, limit, side);
        let max_y = contained_axis_end(self.inner.max_y(), cell, buffer, limit, side);
        if self.inner.min_x() == self.world.min_x() {
            min_x = min_x.max(1);
        }
        if self.inner.max_x() == self.world.max_x() {
            max_x = max_x.min(side - 1);
        }
        if min_x >= max_x || min_y >= max_y {
            return None;
        }
        Some(TileRect {
            min_x,
            min_y,
            max_x,
            max_y,
        })
    }

    fn owns_root_range(self, min: Point, max: Point, z: u8) -> bool {
        let grid = Grid::new();
        grid.cover(prefilter_rect(grid, min, max), z, 0)
            .cells()
            .any(|cell| self.owns(cell))
    }
}

/// A half-open rectangle of tile coordinates at one zoom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TileRect {
    pub(crate) min_x: u32,
    pub(crate) min_y: u32,
    pub(crate) max_x: u32,
    pub(crate) max_y: u32,
}

/// Ownership of every tile between an extract's computed passes and the world
/// artifact, built once from the data bounds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OceanBand {
    pub(super) low: PassGrid<7>,
    pub(super) high: PassGrid<14>,
}

impl OceanBand {
    pub(crate) fn for_bounds(data_bounds: &MercBbox) -> Self {
        Self {
            low: PassGrid::inward(Grid::new(), data_bounds),
            high: PassGrid::inward(Grid::new(), data_bounds),
        }
    }

    /// True when the data bounds cover the world, so the artifact serves
    /// every tile it holds and the computed passes have nothing to do.
    /// Inward snapping cannot make a smaller rectangle contain the world on
    /// any grid, so the two grids always agree here.
    pub(crate) fn is_empty(&self) -> bool {
        self.low.covers_world() && self.high.covers_world()
    }

    /// Whether the computed pass owns this tile's ocean.
    pub(crate) fn computed_owns(&self, z: u8, tx: u32, ty: u32) -> bool {
        !self.is_empty()
            && match OceanPass::for_zoom(z) {
                OceanPass::Low => self.low.owns_address(z, tx, ty),
                OceanPass::High => self.high.owns_address(z, tx, ty),
            }
    }

    /// The tiles at `z` the artifact owns, as the exact rectangle
    /// `computed_owns` leaves (world-edge columns removed), or `None` when it
    /// owns none.
    pub(crate) fn artifact_tile_rect(&self, z: u8) -> Option<TileRect> {
        let side = 1_u32 << z;
        if self.is_empty() {
            return Some(TileRect {
                min_x: 0,
                min_y: 0,
                max_x: side,
                max_y: side,
            });
        }
        match OceanPass::for_zoom(z) {
            OceanPass::Low => self.low.artifact_tile_rect(z, side),
            OceanPass::High => self.high.artifact_tile_rect(z, side),
        }
    }

    /// Hilbert id ranges of the tiles the artifact owns at `z`: the
    /// [`artifact_tile_rect`](Self::artifact_tile_rect), merged into maximal
    /// sorted spans.
    pub(crate) fn artifact_id_ranges(
        &self,
        z: u8,
    ) -> Result<Vec<(u64, u64)>, crate::pipeline::PipelineError> {
        let side = 1_u32 << z;
        let Some(rect) = self.artifact_tile_rect(z) else {
            return Ok(Vec::new());
        };

        let mut ranges = Vec::new();
        collect_hilbert_rect_ranges(z, rect, 0, 0, side, &mut ranges)?;
        ranges.sort_unstable_by_key(|range| range.0);

        // Adjacent quadtree cells form one contiguous Hilbert interval. Merge
        // them so every range is a maximal span within its zoom.
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        Ok(merged)
    }
}

fn collect_hilbert_rect_ranges(
    z: u8,
    rect: TileRect,
    x: u32,
    y: u32,
    side: u32,
    ranges: &mut Vec<(u64, u64)>,
) -> Result<(), crate::pipeline::PipelineError> {
    use crate::tiling::TileId;
    let end_x = x + side;
    let end_y = y + side;
    if end_x <= rect.min_x || x >= rect.max_x || end_y <= rect.min_y || y >= rect.max_y {
        return Ok(());
    }
    if rect.min_x <= x && rect.min_y <= y && rect.max_x >= end_x && rect.max_y >= end_y {
        let last_x = end_x - 1;
        let last_y = end_y - 1;
        let start = [
            TileId::from_coord(z, x, y)?,
            TileId::from_coord(z, last_x, y)?,
            TileId::from_coord(z, x, last_y)?,
            TileId::from_coord(z, last_x, last_y)?,
        ]
        .into_iter()
        .min()
        .expect("four tile corners")
        .raw();
        let length = u64::from(side) * u64::from(side);
        ranges.push((start, start + length));
        return Ok(());
    }
    if side == 1 {
        return Ok(());
    }

    let half = side / 2;
    for (child_x, child_y) in [(x, y), (x + half, y), (x + half, y + half), (x, y + half)] {
        collect_hilbert_rect_ranges(z, rect, child_x, child_y, half, ranges)?;
    }
    Ok(())
}

fn contained_axis_start(inner_min: i32, cell: i64, buffer: i64, side: u32) -> u32 {
    let inner_min = i64::from(inner_min);
    if inner_min <= 0 {
        return 0;
    }
    let numerator = inner_min + buffer;
    let quotient = numerator.div_euclid(cell);
    let rounded = quotient
        + if numerator.rem_euclid(cell) == 0 {
            0
        } else {
            1
        };
    u32::try_from(rounded.clamp(0, i64::from(side))).expect("tile coordinate fits u32")
}

fn contained_axis_end(inner_max: i32, cell: i64, buffer: i64, limit: i64, side: u32) -> u32 {
    let inner_max = i64::from(inner_max);
    if inner_max >= limit {
        return side;
    }
    let end = (inner_max - buffer).div_euclid(cell);
    u32::try_from(end.clamp(0, i64::from(side))).expect("tile coordinate fits u32")
}

/// Check the same root range as the pyramid using the shapefile record bbox.
/// Rounded vertex bounds are enclosed by the rounded header bbox.
///
/// Serving the band from a prepared source representation carried inside
/// the artifact (quantized rings, record and edge indexes, a pre-dissolved
/// low-grid topology) was weighed and refused on measurement (denmark
/// artifact-active, 2026-12-02, ocean phase 861 ms of 2.7 s): decode,
/// projection and quantization are about 15 ms CPU and the shapefile hash
/// stays because the cache contract revalidates the key. Everything heavy -
/// the extract clip, the low union of the clipped pieces, descent over band
/// cells - takes the extract bbox as input under today's order, and the
/// pyramid's root choice depends on each piece's clipped extent, so
/// precomputing any of it changes output. Prepared overlay segments for the
/// clip would be byte-exact but freeze the engine's segment stream into the
/// durable artifact to save part of one 167 ms stage.
pub(super) fn pass_owns_root_range(
    min: Point,
    max: Point,
    band: &OceanBand,
    pass: OceanPass,
) -> bool {
    !band.is_empty()
        && match pass {
            OceanPass::Low => band.low.owns_root_range(min, max, pass.first_zoom()),
            OceanPass::High => band.high.owns_root_range(min, max, pass.first_zoom()),
        }
}

fn prefilter_rect<const G: u8>(grid: Grid<G>, min: Point, max: Point) -> Rect<Base<G>> {
    let scale = Grid::<G>::SCALE;
    let snap = |value: f64| -> i32 {
        #[allow(clippy::cast_possible_truncation)]
        let value = (value * scale as f64).round() as i64;
        i32::try_from(value.clamp(0, scale)).expect("ocean base coordinate fits i32")
    };
    Rect::new(
        grid.space(),
        snap(min.x),
        snap(min.y),
        snap(max.x),
        snap(max.y),
    )
}

/// True if outer contains inner, including its boundary.
pub(super) fn rect_contains<Sp: SpaceTag>(outer: Rect<Sp>, inner: Rect<Sp>) -> bool {
    outer.min_x() <= inner.min_x()
        && outer.min_y() <= inner.min_y()
        && outer.max_x() >= inner.max_x()
        && outer.max_y() >= inner.max_y()
}

/// The data bounds on a pass grid, rounded outward.
pub(super) fn data_clip_rect<const G: u8>(grid: Grid<G>, bounds: &MercBbox) -> Rect<Base<G>> {
    let scale = Grid::<G>::SCALE;
    Rect::new(
        grid.space(),
        merc_floor(bounds.min_x, scale),
        merc_floor(bounds.min_y, scale),
        merc_ceil(bounds.max_x, scale),
        merc_ceil(bounds.max_y, scale),
    )
}

fn merc_floor(v: f64, scale: i64) -> i32 {
    #[allow(clippy::cast_possible_truncation)]
    let q = (v * scale as f64).floor() as i64;
    i32::try_from(q.clamp(0, scale)).expect("base ocean coordinate fits i32")
}

fn merc_ceil(v: f64, scale: i64) -> i32 {
    #[allow(clippy::cast_possible_truncation)]
    let q = (v * scale as f64).ceil() as i64;
    i32::try_from(q.clamp(0, scale)).expect("base ocean coordinate fits i32")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> MercBbox {
        MercBbox {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 1.0,
            max_y: 1.0,
        }
    }

    #[test]
    fn pass_grid_inward_keeps_inverted_rect() {
        let grid = Grid::<7>::new();
        let bounds = MercBbox {
            min_x: 0.5 + 1e-10,
            max_x: 0.5 + 2e-10,
            ..world()
        };
        let pass = PassGrid::inward(grid, &bounds);
        assert_eq!(pass.inner.min_x(), pass.inner.max_x() + 1);
        assert!(pass.owns(grid.cell(0, 0, 0).expect("root cell")));
    }

    #[test]
    fn band_answers_for_unminted_addresses_are_unchanged() {
        let regional = MercBbox {
            min_x: 0.25,
            min_y: 0.25,
            max_x: 0.75,
            max_y: 0.75,
        };
        let sliver = MercBbox {
            min_x: 0.5,
            max_x: 0.5 + 1e-10,
            ..regional
        };
        let edge = MercBbox {
            max_x: 1.0,
            ..regional
        };
        for (bounds, expected) in [
            (world(), [false, false, false]),
            (regional, [true, true, true]),
            (sliver, [true, true, true]),
            (edge, [false, true, true]),
        ] {
            let band = OceanBand::for_bounds(&bounds);
            for z in [7, 14] {
                let side = 1 << z;
                assert_eq!(band.computed_owns(z, side, side / 2), expected[0]);
                assert_eq!(band.computed_owns(z, side / 2, side), expected[1]);
                assert_eq!(band.computed_owns(z + 1, 0, 0), expected[2]);
            }
        }
    }

    #[test]
    fn ocean_band_tile_world_has_no_band_at_edges_or_corners() {
        let band = OceanBand::for_bounds(&world());
        assert!(band.is_empty());
        for z in [0, 7, 8, 14] {
            let edge = (1_u32 << z) - 1;
            for (x, y) in [(0, 0), (edge, 0), (0, edge), (edge, edge)] {
                assert!(!band.computed_owns(z, x, y));
            }
        }
    }

    #[test]
    fn ocean_band_tile_inward_sliver_and_world_edge_are_safe_band() {
        let bounds = MercBbox {
            min_x: 0.000_000_01,
            min_y: 0.2,
            max_x: 0.8,
            max_y: 0.8,
        };
        let band = OceanBand::for_bounds(&bounds);
        assert!(band.computed_owns(14, 0, 4_000));
        let edge_bounds = MercBbox {
            min_x: 0.0,
            min_y: 0.2,
            max_x: 0.8,
            max_y: 0.8,
        };
        let edge = OceanBand::for_bounds(&edge_bounds);
        assert!(edge.computed_owns(14, 0, 4_000));
    }

    #[test]
    fn ocean_band_tile_respects_the_128_unit_inner_edge_buffer() {
        let cell = 4_096;
        let world_scale = f64::from(1 << 26);
        // Tile (14, 100, 200) needs 128 units of clearance on both axes.
        // The bounds reach the y buffer exactly in both cases.
        let at_buffer = MercBbox {
            min_x: f64::from(100 * cell - 128) / world_scale,
            min_y: f64::from(200 * cell - 128) / world_scale,
            ..world()
        };
        let one_unit_short = MercBbox {
            min_x: f64::from(100 * cell - 127) / world_scale,
            ..at_buffer
        };

        let band = OceanBand::for_bounds(&one_unit_short);
        assert!(band.computed_owns(14, 100, 200));
        let artifact = band.artifact_tile_rect(14).expect("artifact interior");
        assert_eq!(artifact.min_x, 101);

        let band = OceanBand::for_bounds(&at_buffer);
        assert!(!band.computed_owns(14, 100, 200));
        let artifact = band.artifact_tile_rect(14).expect("artifact interior");
        assert_eq!(artifact.min_x, 100);
    }

    #[test]
    fn ocean_band_tile_keeps_the_right_world_edge_computed() {
        let band = OceanBand::for_bounds(&MercBbox {
            min_x: 0.2,
            min_y: 0.2,
            max_x: 1.0,
            max_y: 0.8,
        });
        assert!(band.computed_owns(14, (1 << 14) - 1, 4_000));
    }

    #[test]
    fn each_zoom_is_owned_on_its_own_pass_grid() {
        // A z7 tile is judged on the z7 grid and a z8 tile on the z14 grid,
        // whatever spelling named the shapefiles.
        let band = OceanBand::for_bounds(&MercBbox {
            min_x: 0.3,
            min_y: 0.3,
            max_x: 0.7,
            max_y: 0.7,
        });
        for z in [7, 8, 14] {
            let center = 1_u32 << (z - 1);
            assert!(!band.computed_owns(z, center, center));
            assert!(band.computed_owns(z, 0, center));
        }
    }

    #[test]
    fn ocean_band_tile_clamps_polar_edges() {
        let band = OceanBand::for_bounds(&MercBbox {
            min_x: 0.2,
            min_y: 0.0,
            max_x: 0.8,
            max_y: 0.7,
        });
        // Bounds that REACH the world top edge behave like the world there:
        // the buffered footprint is clipped by the world rect before the
        // containment test, and the computed clip at y=0 is identical to the
        // world build's - so the top row is NOT band.
        assert!(!band.computed_owns(14, 5_000, 0));
        // The bottom row lies entirely OUTSIDE the data bounds: it must be
        // band (computed owns it and emits nothing), or the artifact would
        // inject ocean beyond the extract's coverage.
        assert!(band.computed_owns(14, 5_000, (1 << 14) - 1));
    }

    /// Bounds that exercise the interior, every world edge, the antimeridian
    /// columns and the world itself.
    fn ownership_bounds() -> [MercBbox; 5] {
        [
            MercBbox {
                min_x: 0.31,
                min_y: 0.28,
                max_x: 0.62,
                max_y: 0.71,
            },
            world(),
            MercBbox {
                min_x: 0.0,
                min_y: 0.0,
                max_x: 0.62,
                max_y: 0.71,
            },
            MercBbox {
                min_x: 0.31,
                min_y: 0.28,
                max_x: 1.0,
                max_y: 1.0,
            },
            MercBbox {
                min_x: 0.0,
                min_y: 0.4,
                max_x: 1.0,
                max_y: 0.45,
            },
        ]
    }

    #[test]
    fn artifact_rect_is_the_exact_complement_and_ownership_is_downward_closed() {
        for bounds in ownership_bounds() {
            let band = OceanBand::for_bounds(&bounds);
            for z in 0..=9_u8 {
                let rect = band.artifact_tile_rect(z);
                let side = 1_u32 << z;
                for ty in 0..side {
                    for tx in 0..side {
                        let in_rect = rect.is_some_and(|r| {
                            r.min_x <= tx && tx < r.max_x && r.min_y <= ty && ty < r.max_y
                        });
                        let computed = band.computed_owns(z, tx, ty);
                        assert_ne!(
                            computed, in_rect,
                            "tile z{z}/{tx}/{ty} in {bounds:?} must have one ocean owner"
                        );
                        // Traversal prunes an artifact-owned cell's subtree,
                        // so within one pass its children must be
                        // artifact-owned too.
                        if !computed && z < OceanPass::for_zoom(z).last_zoom() {
                            for (cx, cy) in [
                                (2 * tx, 2 * ty),
                                (2 * tx + 1, 2 * ty),
                                (2 * tx, 2 * ty + 1),
                                (2 * tx + 1, 2 * ty + 1),
                            ] {
                                assert!(
                                    !band.computed_owns(z + 1, cx, cy),
                                    "child of artifact-owned z{z}/{tx}/{ty} in {bounds:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
