//! Integer polygon emission on the base and zoom grids.
//!
//! OSM and ocean inputs use the same [`pyramid`] for polygon emission.
//! [`polygon::Polygon`] carries the ring roles and pipeline state.
//! [`frame`] quantizes on the base grid and confines zoom coordinates to cell emission. [`ring`] handles ring cleanup, orientation, area
//! and pin masks. [`simplify`] provides integer simplification and thinning.
//! [`boolean`] wraps the in-tree [`super::overlay`] engine for Simplify and
//! Intersect with NonZero fill. [`clip_rect`] supplies a rectangle fast path,
//! and [`encode`] writes tile-local MVT polygon commands.

pub(crate) mod boolean;
mod clip_rect;
mod encode;
pub(crate) mod frame;
pub(crate) mod polygon;
pub(crate) mod pyramid;
pub(crate) mod ring;
mod simplify;
pub(crate) mod space;

use super::overlay::BoolOverlay;
pub(super) use super::overlay::Contour;
pub(crate) use super::overlay::IntPoint;

// Raw test input and point-for-point projections for the differential oracles.
#[cfg(test)]
pub(crate) type RawPolygonFixture = Vec<Contour>;
#[cfg(test)]
pub(crate) type RawPolygonFixtures = Vec<RawPolygonFixture>;
use simplify::{DpScratch, VwScratch};
use std::ops::Range;

#[cfg(test)]
pub(crate) mod test_support;

pub(crate) struct IntEmitScratch {
    tile_points: Vec<(i32, i32)>,
    tile_ranges: Vec<Range<usize>>,
    geom_buf: Vec<u32>,
    dp: DpScratch,
    vw: VwScratch,
    overlay: BoolOverlay,
    rect_contour: Contour,
}

impl IntEmitScratch {
    pub(crate) fn new() -> Self {
        Self {
            tile_points: Vec::new(),
            tile_ranges: Vec::new(),
            geom_buf: Vec::new(),
            dp: DpScratch::default(),
            vw: VwScratch::default(),
            overlay: BoolOverlay::new(),
            rect_contour: Vec::with_capacity(4),
        }
    }

    fn recycle_batch<Sp, St>(&mut self, batch: &mut Vec<polygon::Polygon<Sp, St>>) {
        let pool = self.overlay.contour_pool();
        for polygon in batch.drain(..) {
            pool.recycle(polygon.into_storage());
        }
    }

    #[cfg(test)]
    fn take_shape(&mut self, ring_count: usize) -> RawPolygonFixture {
        let pool = self.overlay.contour_pool();
        let mut shell = pool.take_shell(ring_count);
        for _ in 0..ring_count {
            shell.push(pool.take_contour(0));
        }
        shell
    }

    fn recycle_polygon<Sp, St>(&mut self, polygon: polygon::Polygon<Sp, St>) {
        self.overlay.contour_pool().recycle(polygon.into_storage());
    }
}
