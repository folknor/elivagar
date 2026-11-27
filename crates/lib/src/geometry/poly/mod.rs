//! Integer polygon emission on the base and zoom grids.

pub(crate) mod boolean;
mod clip_rect;
mod encode;
pub(crate) mod pyramid;
pub(crate) mod ring;
mod simplify;
pub(crate) mod space;

use super::overlay::{BoolOverlay, Contour};
pub(crate) use super::overlay::{IntPoint, Shape, Shapes};
use simplify::{DpScratch, VwScratch};
use std::ops::Range;

#[cfg(test)]
mod test_support;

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

    fn recycle_shapes(&mut self, shapes: &mut Shapes) {
        self.overlay.recycle(shapes);
    }

    fn take_shape(&mut self, ring_count: usize) -> Shape {
        self.overlay.take_shape(ring_count)
    }

    fn recycle_owned_shape(&mut self, shape: Shape) {
        self.overlay.recycle_owned_shape(shape);
    }

    fn recycle_shapes_from(&mut self, shapes: &mut Shapes, start: usize) {
        self.overlay.recycle_from(shapes, start);
    }

    fn recycle_contours_from(&mut self, shape: &mut Shape, start: usize) {
        self.overlay.recycle_contours_from(shape, start);
    }
}
