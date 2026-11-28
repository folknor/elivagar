//! Witnesses for the coordinate spaces used by polygon emission.
//!
//! A `Space<Sp>` is required by every raw polygon and rect constructor.
//! `Space::new` is private to this module, so only `frame` and its children
//! can introduce a space from nothing: [`grid::Grid::space`] for `Base<G>`,
//! and the cell frame in [`cell`] for its private zoom space.
//! Space-preserving code takes the witness from its input
//! (`Polygon::space`, `Rect::space`). The tag certifies the space a value
//! was declared in, not that its coordinates belong there; the raw
//! boundaries that write coordinates are audited, not type-checked.

use std::marker::PhantomData;

use super::polygon::{Draft, Pinned, Polygon, Rect};
use rustc_hash::FxHashSet;

pub(crate) mod cell;
pub(super) mod full;
pub(crate) mod grid;

mod sealed {
    pub trait Sealed {}
}

pub(crate) trait SpaceTag: sealed::Sealed + Copy {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Base<const G: u8>;

impl<const G: u8> sealed::Sealed for Base<G> {}
impl<const G: u8> SpaceTag for Base<G> {}

/// The overlay port's output before its caller attaches the input's space.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(in crate::geometry) struct Unplaced;

pub(crate) struct Space<Sp>(PhantomData<Sp>);

impl<Sp> Clone for Space<Sp> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Sp> Copy for Space<Sp> {}

impl<Sp: SpaceTag> Space<Sp> {
    const fn new() -> Self {
        Self(PhantomData)
    }

    pub(super) fn of_rect(_: &Rect<Sp>) -> Self {
        Self::new()
    }

    pub(super) fn of_polygon<St>(_: &Polygon<Sp, St>) -> Self {
        Self::new()
    }
}

pub(crate) struct PinSet<Sp> {
    points: FxHashSet<(i32, i32)>,
    space: PhantomData<Sp>,
}

impl<Sp> Default for PinSet<Sp> {
    fn default() -> Self {
        Self {
            points: FxHashSet::default(),
            space: PhantomData,
        }
    }
}

impl<Sp: SpaceTag> PinSet<Sp> {
    pub(crate) fn insert(&mut self, point: super::IntPoint) {
        self.points.insert((point.x, point.y));
    }

    pub(crate) fn extend_translated(
        &mut self,
        other: &Self,
        shift: i64,
    ) -> Result<(), grid::Unrepresentable> {
        for &(x, y) in &other.points {
            self.insert(grid::translate_x(super::IntPoint::new(x, y), shift)?);
        }
        Ok(())
    }

    pub(crate) fn extend_from_pinned(&mut self, pinned: &Pinned<'_, Sp, Draft>) {
        self.points
            .extend(pinned.pinned_points().map(|p| (p.x, p.y)));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub(crate) fn contains(&self, point: super::IntPoint) -> bool {
        self.points.contains(&(point.x, point.y))
    }

    pub(crate) fn clear(&mut self) {
        self.points.clear();
    }
}
