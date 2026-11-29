//! OSM line geometry on the shared base grid: quantize each world copy onto
//! `Base<14>`, simplify per zoom in base space, select cells by the inclusive
//! buffered cover, clip in base space against each cell's buffered rect,
//! then rescale and localize. See `reference/coordinates.md`.

use super::OSM_GRID;
use super::poly::IntPoint;
use super::poly::frame::Base;
use super::poly::polygon::Rect;
use crate::tiling::MAX_ZOOM;

pub(crate) mod clip;
pub(crate) mod cover;
pub(crate) mod quantize;
pub(crate) mod route;
pub(crate) mod simplify;
pub(crate) mod tile;

pub(crate) type BaseRect = Rect<Base<MAX_ZOOM>>;

#[derive(Default)]
pub(crate) struct BaseLine {
    /// Consecutive duplicates collapse. Nonconstant closed lines repeat the start.
    pub(crate) points: Vec<IntPoint>,
    /// Index-parallel to `points`; a closed line's two start copies agree.
    pub(crate) pins: Vec<bool>,
    /// Classified from the bit-identical float source endpoints, never
    /// recomputed from the integers.
    pub(crate) closed: bool,
}

impl BaseLine {
    fn push(&mut self, p: IntPoint, pinned: bool) {
        if self.points.last() == Some(&p) {
            *self.pins.last_mut().expect("previous point has a pin flag") |= pinned;
        } else {
            self.points.push(p);
            self.pins.push(pinned);
        }
    }

    fn close_cycle(&mut self) {
        if self.points.len() < 2 {
            return;
        }
        if self.points.first() == self.points.last() {
            let last = self.pins.len() - 1;
            let pinned = self.pins[0] || self.pins[last];
            self.pins[0] = pinned;
            self.pins[last] = pinned;
        } else {
            self.points.push(self.points[0]);
            self.pins.push(self.pins[0]);
        }
    }

    pub(crate) fn bbox(&self) -> BaseRect {
        super::poly::space::point_bbox(OSM_GRID.space(), self.points.iter())
            .expect("a line with a bbox has points")
    }

    /// Rotate a closed line to its least `(y, x, pinned)` start, pins moving
    /// with their vertices. Open lines and constant loops are unchanged.
    pub(crate) fn canonicalize_cycle(&mut self) {
        if self.closed && self.points.len() > 2 {
            self.points.pop();
            self.pins.pop();
            let start = self.cycle_start(self.points.len());
            self.points.rotate_left(start);
            self.pins.rotate_left(start);
            self.points.push(self.points[0]);
            self.pins.push(self.pins[0]);
        }
    }

    fn cycle_start(&self, len: usize) -> usize {
        super::rotation::least_rotation_by(len, |i, j| {
            let a = self.points[i];
            let b = self.points[j];
            (a.y, a.x, self.pins[i]).cmp(&(b.y, b.x, self.pins[j]))
        })
    }
}

#[derive(Default)]
pub(crate) struct LineScratch {
    pub(crate) base: BaseLine,
    pub(crate) simplified: BaseLine,
    pub(crate) dp: simplify::DpScratch,
    pub(crate) piece: Vec<IntPoint>,
    pub(crate) tile: Vec<(i32, i32)>,
    /// Sorted cell and segment incidences from `route::route`.
    pub(crate) pairs: Vec<u64>,
}

#[cfg(test)]
mod tests;
