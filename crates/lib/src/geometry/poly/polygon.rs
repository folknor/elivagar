//! Owned, nonempty polygon components with role-aware access.

use std::marker::PhantomData;

use super::Contour;
use super::frame::{Space, SpaceTag, Unplaced};
use super::ring::orient_ring;
use super::space::point_bbox;
use crate::geometry::polygon::RingOrientation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingRole {
    Outer,
    Hole,
}

impl RingRole {
    pub(crate) const fn orientation(self) -> RingOrientation {
        match self {
            Self::Outer => RingOrientation::Positive,
            Self::Hole => RingOrientation::Negative,
        }
    }

    #[cfg(test)]
    pub(super) const fn at(index: usize) -> Self {
        if index == 0 { Self::Outer } else { Self::Hole }
    }
}

/// Pre-normalization: built by quantize and rescale, edited by simplify.
/// Ring slots mean "came from the outer"; orientation is forced where the
/// shoelace has a sign; simplicity is not promised. The weakest state, so a
/// verbatim copy of any other state into a draft is sound.
pub(crate) struct Draft;

/// Overlay output after the adapter cleanup in `boolean.rs`, the only place
/// it is minted. Not "simple rings": an outer may revisit a vertex where the
/// extractor walked a touching pocket.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(crate) struct Normalized;
/// Descent input: normalized at the root, then cut by the fast clip, which
/// may leave an outer and a hole sharing a segment of the cut line. Weaker
/// than normalized, stronger than draft.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(crate) struct Fragment;
/// Raw port extraction output, before `boolean.rs` cleans and certifies it.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(in crate::geometry) struct Extracted;

#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(crate) struct Polygon<Sp, St> {
    rings: Vec<Contour>,
    /// Normal-form certificate: `normalize_into` would return these rings,
    /// vertex for vertex and from the same start, at any area threshold the
    /// shape meets. Minted only after the port
    /// reported a singleton outer perfect and correctly wound, so cleanup
    /// removed and reoriented nothing and a second run reaches the same
    /// verdict on the same points (`clean_perfect_singleton`). Carried only by verbatim copies and
    /// retags; every constructor that builds or edits rings starts it false.
    /// It is a fact about the stored points, not about the type state, so it
    /// lives beside them: one cut can copy one shape and rebuild another.
    normal_form: bool,
    state: PhantomData<(Sp, St)>,
}

impl<Sp: SpaceTag, St> Polygon<Sp, St> {
    pub(crate) fn space(&self) -> Space<Sp> {
        Space::of_polygon(self)
    }

    /// Bounds of every ring, holes included: a draft's hole is not
    /// guaranteed to lie inside its outer (OSM multipolygons, shapefile
    /// records), and the ocean containment skip and the OSM fanout count
    /// read this bbox before any normalization.
    pub(crate) fn bbox(&self) -> Rect<Sp> {
        point_bbox(self.space(), self.rings().flat_map(|(_, ring)| ring))
            .expect("a polygon has points in its outer")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect<Sp> {
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
    space: PhantomData<Sp>,
}

impl<Sp: SpaceTag> Rect<Sp> {
    pub(crate) const fn new(_: Space<Sp>, min_x: i32, min_y: i32, max_x: i32, max_y: i32) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
            space: PhantomData,
        }
    }

    pub(crate) fn space(&self) -> Space<Sp> {
        Space::of_rect(self)
    }

    pub(crate) fn intersection(self, other: Self) -> Self {
        Self::new(
            self.space(),
            self.min_x.max(other.min_x),
            self.min_y.max(other.min_y),
            self.max_x.min(other.max_x),
            self.max_y.min(other.max_y),
        )
    }

    pub(crate) const fn min_x(self) -> i32 {
        self.min_x
    }
    pub(crate) const fn min_y(self) -> i32 {
        self.min_y
    }
    pub(crate) const fn max_x(self) -> i32 {
        self.max_x
    }
    pub(crate) const fn max_y(self) -> i32 {
        self.max_y
    }
}

pub(crate) use super::frame::PinSet;

impl<Sp, St> Polygon<Sp, St> {
    pub(crate) fn outer(&self) -> &Contour {
        &self.rings[0]
    }

    pub(crate) fn holes(&self) -> &[Contour] {
        &self.rings[1..]
    }

    pub(crate) fn rings(&self) -> impl Iterator<Item = (RingRole, &Contour)> {
        std::iter::once((RingRole::Outer, self.outer()))
            .chain(self.holes().iter().map(|hole| (RingRole::Hole, hole)))
    }

    pub(super) fn encoding_rings(&self) -> &[Contour] {
        &self.rings
    }

    pub(crate) fn into_storage(self) -> Vec<Contour> {
        self.rings
    }
}

/// Idle contour and shell buffers kept for reuse, each in a bounded cache.
///
/// A pool admits a recycled buffer only while its cache has a free slot and
/// the buffer's capacity fits the cache's byte bound; anything else is
/// freed. Without the bound a pool kept every buffer it was ever handed:
/// ocean jobs cut on one scratch are recycled on another, so inflow on a
/// long-lived scratch outruns its takes, and on the world ocean build the
/// per-worker pools reached about a million contours and a million shells
/// each, 5 GB across 32 workers, alive into assemble. A cache's backing
/// vector grows no further than its slot count, which also bounds the scan
/// a take makes.
#[derive(Default)]
pub(crate) struct ContourPool {
    contours: BoundedCache<super::IntPoint>,
    shells: BoundedCache<Contour>,
}

const CONTOUR_SLOTS: usize = 4096;
const CONTOUR_BYTES: usize = 8 << 20;
const SHELL_SLOTS: usize = 4096;
const SHELL_BYTES: usize = 1 << 20;

impl ContourPool {
    pub(in crate::geometry) fn take_contour(&mut self, capacity: usize) -> Contour {
        self.contours.take(capacity)
    }

    pub(in crate::geometry) fn take_shell(&mut self, capacity: usize) -> Vec<Contour> {
        let mut shell = self.shells.take(capacity);
        shell.reserve_exact(capacity);
        shell
    }

    pub(in crate::geometry) fn recycle_contour(&mut self, mut contour: Contour) {
        contour.clear();
        self.contours.admit(contour, CONTOUR_SLOTS, CONTOUR_BYTES);
    }

    pub(crate) fn recycle(&mut self, mut shell: Vec<Contour>) {
        self.recycle_from(&mut shell, 0);
        self.shells.admit(shell, SHELL_SLOTS, SHELL_BYTES);
    }

    /// Heap bytes the cached buffers and both backing vectors hold, by
    /// capacity.
    pub(crate) fn pooled_bytes(&self) -> usize {
        self.contours.bytes() + self.shells.bytes()
    }

    fn recycle_from(&mut self, shell: &mut Vec<Contour>, start: usize) {
        for contour in shell.drain(start..) {
            self.recycle_contour(contour);
        }
    }
}

/// Empty buffers with their summed element capacity tracked.
struct BoundedCache<T> {
    buffers: Vec<Vec<T>>,
    elements: usize,
}

impl<T> Default for BoundedCache<T> {
    fn default() -> Self {
        Self {
            buffers: Vec::new(),
            elements: 0,
        }
    }
}

impl<T> BoundedCache<T> {
    /// The most recently cached buffer that holds `needed`, else the
    /// largest one, else a fresh buffer.
    fn take(&mut self, needed: usize) -> Vec<T> {
        let pool = &mut self.buffers;
        let index = pool
            .iter()
            .rposition(|buffer| buffer.capacity() >= needed)
            .or_else(|| {
                pool.iter()
                    .enumerate()
                    .max_by_key(|(_, buffer)| buffer.capacity())
                    .map(|(index, _)| index)
            });
        let buffer = index.map_or_else(Vec::new, |index| pool.swap_remove(index));
        self.elements -= buffer.capacity();
        buffer
    }

    /// Caches an empty `buffer` if a slot is free and its capacity fits
    /// `max_bytes`; frees it otherwise. The backing vector grows by
    /// doubling, clamped to `max_slots`.
    fn admit(&mut self, buffer: Vec<T>, max_slots: usize, max_bytes: usize) {
        debug_assert!(buffer.is_empty());
        let elements = self.elements + buffer.capacity();
        if buffer.capacity() == 0
            || self.buffers.len() >= max_slots
            || elements * size_of::<T>() > max_bytes
        {
            return;
        }
        if self.buffers.len() == self.buffers.capacity() {
            let grown = (self.buffers.capacity() * 2).clamp(4, max_slots);
            self.buffers.reserve_exact(grown - self.buffers.len());
        }
        self.elements = elements;
        self.buffers.push(buffer);
    }

    fn bytes(&self) -> usize {
        self.elements * size_of::<T>() + self.buffers.capacity() * size_of::<Vec<T>>()
    }
}

pub(crate) struct PolygonBuilder<'p, Sp> {
    space: PhantomData<Sp>,
    pool: &'p mut ContourPool,
    shell: Vec<Contour>,
}

pub(crate) struct HoleBuilder<'p, Sp>(PolygonBuilder<'p, Sp>);

impl<'p, Sp: SpaceTag> PolygonBuilder<'p, Sp> {
    pub(in crate::geometry::poly) fn new(
        _: Space<Sp>,
        pool: &'p mut ContourPool,
        ring_hint: usize,
    ) -> Self {
        let shell = pool.take_shell(ring_hint);
        Self {
            pool,
            shell,
            space: PhantomData,
        }
    }

    pub(crate) fn push_outer(
        mut self,
        fill: impl FnOnce(&mut Contour) -> bool,
    ) -> Option<HoleBuilder<'p, Sp>> {
        if self.push(RingRole::Outer, fill) {
            Some(HoleBuilder(self))
        } else {
            self.pool.recycle(self.shell);
            None
        }
    }

    fn push(&mut self, role: RingRole, fill: impl FnOnce(&mut Contour) -> bool) -> bool {
        let mut ring = self.pool.take_contour(0);
        if fill(&mut ring) {
            debug_assert!(ring.len() >= 3);
            orient_ring(&mut ring, role);
            self.shell.push(ring);
            true
        } else {
            self.pool.recycle_contour(ring);
            false
        }
    }
}

impl<Sp: SpaceTag> HoleBuilder<'_, Sp> {
    pub(crate) fn push_hole(&mut self, fill: impl FnOnce(&mut Contour) -> bool) {
        self.0.push(RingRole::Hole, fill);
    }

    pub(crate) fn finish(self) -> Polygon<Sp, Draft> {
        Polygon {
            rings: self.0.shell,
            normal_form: false,
            state: PhantomData,
        }
    }
}

/// Scratch allocation for point-aligned pin masks.
#[derive(Default)]
pub(crate) struct PinnedRings {
    rings: Vec<Vec<bool>>,
}

impl PinnedRings {
    pub(super) fn clear(&mut self) {
        self.rings.clear();
    }

    pub(crate) fn fill_for<'a, Sp, St>(
        &'a mut self,
        polygon: &'a Polygon<Sp, St>,
        fill: impl FnMut(RingRole, &Contour, &mut Vec<bool>),
    ) -> PinnedRef<'a, Sp, St> {
        self.fill(polygon, fill);
        PinnedRef {
            polygon,
            masks: self,
        }
    }

    fn fill<Sp, St>(
        &mut self,
        polygon: &Polygon<Sp, St>,
        mut fill: impl FnMut(RingRole, &Contour, &mut Vec<bool>),
    ) {
        self.rings.resize_with(polygon.ring_count(), Vec::new);
        for ((role, ring), flags) in polygon.rings().zip(&mut self.rings) {
            flags.clear();
            fill(role, ring, flags);
        }
        self.validate(polygon);
    }

    fn validate<Sp, St>(&self, polygon: &Polygon<Sp, St>) {
        debug_assert_eq!(
            self.rings.len(),
            polygon.ring_count(),
            "pinned ring count does not match shape ring count"
        );
        debug_assert!(
            polygon
                .rings()
                .zip(&self.rings)
                .all(|((_, ring), flags)| ring.len() == flags.len()),
            "pinned ring point count does not match pin flag count"
        );
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.rings.is_empty()
    }

    #[cfg(test)]
    pub(super) fn fill_for_shape(
        &mut self,
        shape: &[Contour],
        mut fill: impl FnMut(usize, &Contour, &mut Vec<bool>),
    ) {
        self.rings.resize_with(shape.len(), Vec::new);
        for (idx, (ring, flags)) in shape.iter().zip(&mut self.rings).enumerate() {
            flags.clear();
            fill(idx, ring, flags);
            assert_eq!(
                ring.len(),
                flags.len(),
                "pinned ring point count does not match pin flag count"
            );
        }
    }

    #[cfg(test)]
    pub(super) fn pair_fixture<Sp>(
        &mut self,
        polygon: Polygon<Sp, Draft>,
    ) -> Pinned<'_, Sp, Draft> {
        self.validate(&polygon);
        Pinned {
            polygon,
            masks: self,
        }
    }
}

pub(crate) struct Pinned<'m, Sp, St> {
    polygon: Polygon<Sp, St>,
    masks: &'m mut PinnedRings,
}

impl<Sp: SpaceTag> Pinned<'_, Sp, Draft> {
    pub(crate) fn pinned_points(&self) -> impl Iterator<Item = super::IntPoint> + '_ {
        pinned_points(&self.polygon, &self.masks.rings)
    }

    pub(crate) fn unpin(self) -> Polygon<Sp, Draft> {
        self.polygon
    }
}

fn pinned_points<'a, Sp, St>(
    polygon: &'a Polygon<Sp, St>,
    masks: &'a [Vec<bool>],
) -> impl Iterator<Item = super::IntPoint> + 'a {
    polygon.rings().zip(masks).flat_map(|((_, ring), flags)| {
        ring.iter()
            .copied()
            .zip(flags)
            .filter_map(|(point, &pinned)| pinned.then_some(point))
    })
}

pub(crate) struct PinnedPolygonBuilder<'p, 'm, Sp> {
    storage: PolygonBuilder<'p, Sp>,
    masks: &'m mut PinnedRings,
}

pub(crate) struct PinnedHoleBuilder<'p, 'm, Sp>(PinnedPolygonBuilder<'p, 'm, Sp>);

impl<'p, 'm, Sp: SpaceTag> PinnedPolygonBuilder<'p, 'm, Sp> {
    pub(in crate::geometry::poly) fn new(
        space: Space<Sp>,
        pool: &'p mut ContourPool,
        masks: &'m mut PinnedRings,
        ring_hint: usize,
    ) -> Self {
        Self {
            storage: PolygonBuilder::new(space, pool, ring_hint),
            masks,
        }
    }

    pub(crate) fn push_outer(
        mut self,
        fill: impl FnOnce(&mut super::ring::PinnedRingMut<'_>) -> bool,
    ) -> Option<PinnedHoleBuilder<'p, 'm, Sp>> {
        if self.push(RingRole::Outer, fill) {
            Some(PinnedHoleBuilder(self))
        } else {
            self.storage.pool.recycle(self.storage.shell);
            self.masks.clear();
            None
        }
    }

    fn push(
        &mut self,
        role: RingRole,
        fill: impl FnOnce(&mut super::ring::PinnedRingMut<'_>) -> bool,
    ) -> bool {
        let index = self.storage.shell.len();
        if index == self.masks.rings.len() {
            self.masks.rings.push(Vec::new());
        }
        let mut ring = self.storage.pool.take_contour(0);
        let flags = &mut self.masks.rings[index];
        flags.clear();
        let mut paired = super::ring::PinnedRingMut::new(&mut ring, flags);
        if fill(&mut paired) {
            debug_assert!(paired.points().len() >= 3);
            paired.orient(role);
            self.storage.shell.push(ring);
            true
        } else {
            self.storage.pool.recycle_contour(ring);
            false
        }
    }
}

impl<'m, Sp: SpaceTag> PinnedHoleBuilder<'_, 'm, Sp> {
    pub(crate) fn push_hole(
        &mut self,
        fill: impl FnOnce(&mut super::ring::PinnedRingMut<'_>) -> bool,
    ) {
        self.0.push(RingRole::Hole, fill);
    }

    pub(crate) fn finish(self) -> Pinned<'m, Sp, Draft> {
        let PinnedPolygonBuilder { storage, masks } = self.0;
        let polygon = HoleBuilder(storage).finish();
        masks.rings.truncate(polygon.rings.len());
        masks.validate(&polygon);
        Pinned { polygon, masks }
    }
}

mod view_sealed {
    pub trait Sealed {}

    impl<Sp, St> Sealed for super::Polygon<Sp, St> {}
    impl<Sp> Sealed for super::SourcePolygonView<'_, Sp> {}
}

pub(crate) trait PolygonView<Sp: SpaceTag>: view_sealed::Sealed {
    fn space(&self) -> Space<Sp>;
    fn rings(&self) -> impl Iterator<Item = (RingRole, &Contour)>;
    fn ring_count(&self) -> usize;
}

impl<Sp: SpaceTag, St> PolygonView<Sp> for Polygon<Sp, St> {
    fn space(&self) -> Space<Sp> {
        self.space()
    }
    fn rings(&self) -> impl Iterator<Item = (RingRole, &Contour)> {
        self.rings()
    }
    fn ring_count(&self) -> usize {
        self.ring_count()
    }
}

/// One source polygon, with its outer and ordered holes supplied explicitly.
pub(crate) struct SourcePolygonView<'a, Sp> {
    pub space: Space<Sp>,
    pub outer: &'a Contour,
    pub holes: &'a [Contour],
}

impl<Sp: SpaceTag> PolygonView<Sp> for SourcePolygonView<'_, Sp> {
    fn space(&self) -> Space<Sp> {
        self.space
    }

    fn rings(&self) -> impl Iterator<Item = (RingRole, &Contour)> {
        std::iter::once((RingRole::Outer, self.outer))
            .chain(self.holes.iter().map(|hole| (RingRole::Hole, hole)))
    }

    fn ring_count(&self) -> usize {
        1 + self.holes.len()
    }
}

impl<Sp: SpaceTag, St> Polygon<Sp, St> {
    pub(crate) fn source_view(&self) -> SourcePolygonView<'_, Sp> {
        SourcePolygonView {
            space: self.space(),
            outer: self.outer(),
            holes: self.holes(),
        }
    }
}

pub(crate) struct PinnedRef<'a, Sp, St> {
    polygon: &'a Polygon<Sp, St>,
    masks: &'a PinnedRings,
}

impl<Sp, St> PinnedRef<'_, Sp, St> {
    pub(super) fn rings(&self) -> impl Iterator<Item = (RingRole, &Contour, &[bool])> {
        self.polygon
            .rings()
            .zip(&self.masks.rings)
            .map(|((role, ring), flags)| (role, ring, flags.as_slice()))
    }

    pub(super) fn ring_count(&self) -> usize {
        self.polygon.ring_count()
    }
}

impl<Sp: SpaceTag> Polygon<Sp, Draft> {
    #[cfg(test)]
    pub(crate) fn from_fixture(_: Space<Sp>, rings: Vec<Contour>) -> Option<Self> {
        (!rings.is_empty()).then_some(Self {
            rings,
            normal_form: false,
            state: PhantomData,
        })
    }

    pub(super) fn compact(
        self,
        pool: &mut ContourPool,
        keep: impl FnMut(RingRole, &mut Contour) -> bool,
    ) -> Option<Self> {
        self.compact_polygon(pool, keep)
    }

    pub(super) fn copy_from_view(view: &SourcePolygonView<'_, Sp>, pool: &mut ContourPool) -> Self {
        debug_assert!(view.ring_count() > 0);
        let mut rings = pool.take_shell(view.ring_count());
        for (_, source) in view.rings() {
            let mut contour = pool.take_contour(0);
            contour.extend_from_slice(source);
            rings.push(contour);
        }
        Self {
            rings,
            normal_form: false,
            state: PhantomData,
        }
    }
}

impl<Sp, St> Polygon<Sp, St> {
    fn compact_polygon(
        mut self,
        pool: &mut ContourPool,
        keep: impl FnMut(RingRole, &mut Contour) -> bool,
    ) -> Option<Self> {
        if self.compact_rings(pool, keep) {
            Some(self)
        } else {
            pool.recycle(self.rings);
            None
        }
    }

    fn compact_rings(
        &mut self,
        pool: &mut ContourPool,
        mut keep: impl FnMut(RingRole, &mut Contour) -> bool,
    ) -> bool {
        if !keep(RingRole::Outer, &mut self.rings[0]) {
            return false;
        }
        let mut write = 1;
        for read in 1..self.rings.len() {
            if keep(RingRole::Hole, &mut self.rings[read]) {
                self.rings.swap(write, read);
                write += 1;
            }
        }
        pool.recycle_from(&mut self.rings, write);
        true
    }
}

impl<'m, Sp: SpaceTag> Pinned<'m, Sp, Draft> {
    /// Verbatim copy of raw rings and masks into `Sp`. The one caller is the
    /// shift-zero branch of `frame::cell::rescale`, where the base and zoom
    /// coordinates coincide; the witness is the cell frame's.
    pub(super) fn copy_raw_pinned<'src>(
        _: Space<Sp>,
        ring_count: usize,
        source: impl Iterator<Item = (&'src Contour, &'src [bool])>,
        pool: &mut ContourPool,
        masks: &'m mut PinnedRings,
    ) -> Self {
        let mut rings = pool.take_shell(ring_count);
        masks.rings.resize_with(ring_count, Vec::new);
        for ((points, pins), flags) in source.zip(&mut masks.rings) {
            let mut contour = pool.take_contour(0);
            contour.extend_from_slice(points);
            rings.push(contour);
            flags.clear();
            flags.extend_from_slice(pins);
        }
        let polygon = Polygon {
            rings,
            normal_form: false,
            state: PhantomData,
        };
        masks.validate(&polygon);
        Self { polygon, masks }
    }

    pub(super) fn compact(
        self,
        pool: &mut ContourPool,
        mut keep: impl FnMut(RingRole, &mut super::ring::PinnedRingMut<'_>) -> bool,
    ) -> Option<Self> {
        let Self { polygon, masks } = self;
        let mut read = 0;
        let mut write = 0;
        let polygon = polygon.compact(pool, |role, ring| {
            let mut paired = super::ring::PinnedRingMut::new(ring, &mut masks.rings[read]);
            let accepted = keep(role, &mut paired);
            if accepted {
                masks.rings.swap(write, read);
                write += 1;
            }
            read += 1;
            accepted
        });
        masks.rings.truncate(write);
        polygon.map(|polygon| {
            masks.validate(&polygon);
            Self { polygon, masks }
        })
    }

    pub(super) fn fill(
        polygon: Polygon<Sp, Draft>,
        masks: &'m mut PinnedRings,
        fill: impl FnMut(RingRole, &Contour, &mut Vec<bool>),
    ) -> Self {
        masks.fill(&polygon, fill);
        Self { polygon, masks }
    }
}

impl<Sp: SpaceTag> Polygon<Sp, Normalized> {
    pub(super) fn copy_normalized(&self, pool: &mut ContourPool) -> Self {
        let mut rings = pool.take_shell(self.ring_count());
        for (_, contour) in self.rings() {
            let mut copy = pool.take_contour(contour.len());
            copy.extend_from_slice(contour);
            rings.push(copy);
        }
        Self::from_cleaned(self.space(), rings)
    }

    pub(crate) fn translated_x(
        &self,
        shift: i64,
    ) -> Result<Self, super::frame::grid::Unrepresentable> {
        let rings = self
            .rings
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|&point| super::frame::grid::translate_x(point, shift))
                    .collect()
            })
            .collect::<Result<_, _>>()?;
        Ok(Self::from_cleaned(self.space(), rings))
    }

    pub(super) fn from_cleaned(_: Space<Sp>, rings: Vec<Contour>) -> Self {
        debug_assert!(rings.first().is_some_and(|outer| outer.len() >= 3));
        Self {
            rings,
            normal_form: false,
            state: PhantomData,
        }
    }

    /// Certify an unchanged singleton draft the port reported as already
    /// simple, after the adapter's ring cleanup. The draft keeps its own
    /// space. Fragments and normalized polygons are not inputs: a fragment
    /// is not overlay-certified, and retagging one would skip normalization.
    #[cfg(test)]
    pub(super) fn clean_draft(
        polygon: Polygon<Sp, Draft>,
        pool: &mut ContourPool,
        keep: impl FnMut(RingRole, &mut Contour) -> bool,
    ) -> Option<Self> {
        polygon.compact_polygon(pool, keep).map(|p| Self {
            rings: p.rings,
            normal_form: false,
            state: PhantomData,
        })
    }

    /// `clean_draft` for the one production caller: a singleton outer the
    /// port reported perfect and correctly wound. The verdict covers
    /// duplicates and winding, so `keep` changes no point and the result
    /// carries the normal-form certificate.
    pub(super) fn clean_perfect_singleton(
        polygon: Polygon<Sp, Draft>,
        pool: &mut ContourPool,
        keep: impl FnMut(RingRole, &mut Contour) -> bool,
    ) -> Option<Self> {
        debug_assert!(polygon.holes().is_empty());
        polygon.compact_polygon(pool, keep).map(|p| Self {
            rings: p.rings,
            normal_form: true,
            state: PhantomData,
        })
    }

    /// Certify overlay output after the adapter's ring cleanup, attaching
    /// the witness of the overlay's input. This is the only way out of
    /// `Unplaced`.
    pub(super) fn clean(
        _: Space<Sp>,
        polygon: Polygon<Unplaced, Extracted>,
        pool: &mut ContourPool,
        keep: impl FnMut(RingRole, &mut Contour) -> bool,
    ) -> Option<Self> {
        polygon.compact_polygon(pool, keep).map(|p| Self {
            rings: p.rings,
            normal_form: false,
            state: PhantomData,
        })
    }
}

impl Polygon<Unplaced, Extracted> {
    pub(in crate::geometry) fn from_extracted_outer(
        outer: Contour,
        pool: &mut ContourPool,
    ) -> Self {
        debug_assert!(outer.len() >= 3);
        let mut rings = pool.take_shell(1);
        rings.push(outer);
        Self {
            rings,
            normal_form: false,
            state: PhantomData,
        }
    }

    pub(in crate::geometry) fn append_bound_holes(&mut self, holes: &mut Vec<Contour>) {
        debug_assert!(holes.iter().all(|hole| hole.len() >= 3));
        self.rings.append(holes);
    }

    pub(in crate::geometry) fn reserve_holes(&mut self, count: usize) {
        self.rings.reserve(count);
    }

    pub(in crate::geometry) fn push_bound_hole(&mut self, hole: Contour) {
        debug_assert!(hole.len() >= 3);
        self.rings.push(hole);
    }

    pub(in crate::geometry) fn compact_bound(
        batch: &mut Vec<Self>,
        pool: &mut ContourPool,
        mut keep: impl FnMut(&mut Contour) -> bool,
    ) {
        let mut write = 0;
        for read in 0..batch.len() {
            if batch[read].compact_rings(pool, |_, ring| keep(ring)) {
                batch.swap(write, read);
                write += 1;
            }
        }
        for dead in batch.drain(write..) {
            pool.recycle(dead.into_storage());
        }
    }
}

impl<Sp: SpaceTag> Polygon<Sp, Fragment> {
    pub(super) fn from_clipped_outer(_: Space<Sp>, outer: Contour, hole_hint: usize) -> Self {
        debug_assert!(outer.len() >= 3);
        let mut rings = Vec::with_capacity(hole_hint + 1);
        rings.push(outer);
        Self {
            rings,
            normal_form: false,
            state: PhantomData,
        }
    }

    pub(super) fn push_clipped_hole(&mut self, hole: Contour) {
        debug_assert!(hole.len() >= 3);
        self.rings.push(hole);
        self.normal_form = false;
    }

    pub(super) fn copy_verbatim(&self, pool: &mut ContourPool) -> Self {
        let draft = Polygon::copy_from_view(&self.source_view(), pool);
        Self {
            rings: draft.rings,
            normal_form: self.normal_form,
            state: PhantomData,
        }
    }

    /// The normal-form certificate, carried from the root normalization
    /// through identity cuts only. A certified fragment is a singleton
    /// outer that normalization would return unchanged.
    pub(super) const fn is_normal_form(&self) -> bool {
        self.normal_form
    }
}

impl<Sp, St> Polygon<Sp, St> {
    pub(crate) fn ring_count(&self) -> usize {
        self.rings.len()
    }

    pub(crate) fn vertex_count(&self) -> usize {
        self.rings.iter().map(Vec::len).sum()
    }
}

pub(super) fn into_fragments<Sp>(
    batch: Vec<Polygon<Sp, Normalized>>,
) -> Vec<Polygon<Sp, Fragment>> {
    assert_layout::<Sp, Normalized, Sp, Fragment>();
    let ptr = batch.as_ptr().cast::<Polygon<Sp, Fragment>>();
    let capacity = batch.capacity();
    let fragments: Vec<_> = batch
        .into_iter()
        .map(|p| Polygon {
            rings: p.rings,
            normal_form: p.normal_form,
            state: PhantomData,
        })
        .collect();
    debug_assert_eq!(fragments.as_ptr(), ptr);
    debug_assert_eq!(fragments.capacity(), capacity);
    fragments
}

pub(super) fn retag_empty<SA, A, SB, B>(batch: Vec<Polygon<SA, A>>) -> Vec<Polygon<SB, B>> {
    assert!(batch.is_empty(), "retag_empty takes an empty batch only");
    assert_layout::<SA, A, SB, B>();
    let ptr = batch.as_ptr().cast::<Polygon<SB, B>>();
    let capacity = batch.capacity();
    let retagged: Vec<_> = batch
        .into_iter()
        .map(|p| Polygon {
            rings: p.rings,
            normal_form: false,
            state: PhantomData,
        })
        .collect();
    debug_assert_eq!(retagged.as_ptr(), ptr);
    debug_assert_eq!(retagged.capacity(), capacity);
    retagged
}

fn assert_layout<SA, A, SB, B>() {
    const {
        assert!(std::mem::size_of::<Polygon<SA, A>>() == std::mem::size_of::<Polygon<SB, B>>());
        assert!(std::mem::align_of::<Polygon<SA, A>>() == std::mem::align_of::<Polygon<SB, B>>());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::poly::IntPoint;
    use crate::geometry::poly::ring::ring_has_noncollinear_points;
    use crate::geometry::poly::{frame::grid::Grid, test_support::fixture};

    const GRID: Grid<0> = Grid::new();

    #[test]
    fn builder_rejected_outer_recycles_shell_and_yields_nothing() {
        let mut pool = ContourPool::default();
        let shell = pool.take_shell(2);
        let allocation = shell.as_ptr();
        pool.recycle(shell);
        assert!(
            PolygonBuilder::new(GRID.space(), &mut pool, 2)
                .push_outer(|outer| {
                    outer.push(IntPoint::new(0, 0));
                    false
                })
                .is_none()
        );
        let reused = pool.take_shell(2);
        assert_eq!(reused.as_ptr(), allocation);
        assert!(pool.take_contour(0).capacity() >= 1);

        pool.recycle(reused);
        let mut masks = PinnedRings::default();
        assert!(
            PinnedPolygonBuilder::new(GRID.space(), &mut pool, &mut masks, 2)
                .push_outer(|ring| {
                    ring.push_nonduplicate(IntPoint::new(1, 1), true);
                    false
                })
                .is_none()
        );
        let reused = pool.take_shell(2);
        assert_eq!(reused.as_ptr(), allocation);
        assert!(masks.is_empty());
    }

    fn square(lo: i32, hi: i32) -> Contour {
        [(lo, lo), (hi, lo), (hi, hi), (lo, hi)]
            .into_iter()
            .map(|(x, y)| IntPoint::new(x, y))
            .collect()
    }

    #[test]
    fn compact_rejected_outer_consumes_polygon() {
        let mut pool = ContourPool::default();
        let polygon = fixture(GRID.space(), vec![square(0, 12), square(1, 3)]).expect("outer");
        assert!(
            polygon
                .compact(&mut pool, |role, _| {
                    assert_eq!(role, RingRole::Outer);
                    false
                })
                .is_none()
        );
        assert_eq!(pool.contours.buffers.len(), 2);

        let mut masks = PinnedRings::default();
        let polygon = fixture(GRID.space(), vec![square(0, 12), square(1, 3)]).expect("outer");
        let pinned = Pinned::fill(polygon, &mut masks, |_, ring, flags| {
            flags.resize(ring.len(), true);
        });
        assert!(
            pinned
                .compact(&mut pool, |role, _| {
                    assert_eq!(role, RingRole::Outer);
                    false
                })
                .is_none()
        );
        assert!(masks.rings.is_empty());
    }

    #[test]
    fn compact_keeps_hole_order() {
        let holes = [square(1, 3), square(4, 6), square(7, 9)];
        let polygon = fixture(
            GRID.space(),
            vec![
                square(0, 12),
                holes[0].clone(),
                holes[1].clone(),
                holes[2].clone(),
            ],
        )
        .expect("outer");
        let mut pool = ContourPool::default();
        let compacted = polygon
            .compact(&mut pool, |_, ring| *ring != holes[1])
            .expect("outer survived");
        assert_eq!(compacted.holes(), &[holes[0].clone(), holes[2].clone()]);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "pinned ring count does not match shape ring count")]
    fn pinned_point_iteration_rejects_missing_ring_masks() {
        let polygon = fixture(GRID.space(), vec![square(0, 8)]).expect("outer");
        let mut masks = PinnedRings::default();
        let pinned = masks.pair_fixture(polygon);
        assert_eq!(pinned.pinned_points().count(), 0);
    }

    #[test]
    fn pins_follow_ring_ordinal_not_length() {
        let removed = square(1, 3);
        let kept = square(4, 6);
        let polygon = fixture(
            GRID.space(),
            vec![square(0, 8), removed.clone(), kept.clone()],
        )
        .expect("outer");
        let mut masks = PinnedRings::default();
        let mut pool = ContourPool::default();
        let pinned = Pinned::fill(polygon, &mut masks, |_, ring, flags| {
            flags.resize(ring.len(), false);
            if *ring == removed {
                flags[0] = true;
            } else if *ring == kept {
                flags[1] = true;
            }
        });
        let compacted = pinned
            .compact(&mut pool, |_, ring| *ring.points() != removed)
            .expect("outer survived");
        assert!(compacted.pinned_points().eq([kept[1]]));
        assert_eq!(compacted.unpin().holes(), &[kept]);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "pinned ring point count does not match pin flag count")]
    fn pinned_ref_lengths_checked_per_ring() {
        let polygon = fixture(GRID.space(), vec![square(0, 8), square(1, 3)]).expect("outer");
        let mut masks = PinnedRings::default();
        masks.fill_for(&polygon, |role, ring, flags| {
            flags.resize(ring.len() - usize::from(role == RingRole::Hole), false);
        });
    }

    #[test]
    fn into_fragments_reuses_allocation() {
        let mut batch = Vec::with_capacity(8);
        batch.push(Polygon::from_cleaned(GRID.space(), vec![square(0, 8)]));
        let ptr = batch
            .as_ptr()
            .cast::<Polygon<super::super::frame::Base<0>, Fragment>>();
        let capacity = batch.capacity();
        let fragments = into_fragments(batch);
        assert_eq!(fragments.as_ptr(), ptr);
        assert_eq!(fragments.capacity(), capacity);
    }

    #[test]
    fn zero_area_osm_bowtie_keeps_traversal_through_builder() {
        let points = [
            IntPoint::new(1024, 1024),
            IntPoint::new(2048, 2048),
            IntPoint::new(1024, 2048),
            IntPoint::new(2048, 1024),
        ];
        let mut pool = ContourPool::default();
        let polygon = PolygonBuilder::new(GRID.space(), &mut pool, 1)
            .push_outer(|ring| {
                ring.extend_from_slice(&points);
                ring_has_noncollinear_points(ring)
            })
            .expect("crossing ring encloses fill")
            .finish();
        assert_eq!(polygon.outer().as_slice(), &points);
    }

    #[test]
    #[should_panic(expected = "retag_empty takes an empty batch only")]
    fn retag_empty_panics_on_nonempty_batch() {
        let shape = fixture(GRID.space(), vec![square(0, 8)]).expect("outer");
        let _: Vec<Polygon<Unplaced, Extracted>> = retag_empty(vec![shape]);
    }
}
