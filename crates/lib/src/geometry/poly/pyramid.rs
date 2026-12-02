//! Shared polygon emission for OSM and ocean geometry.
//!
//! [`emit_shape_pyramid`] starts from a quantized shape and runs its whole
//! pyramid on the calling thread. [`run_range`] recursively halves the longer
//! axis of its top-zoom tile range and clips each half to its buffered
//! rectangle. A parallel producer instead calls [`prepare_shape_job`] and
//! [`run_job`], which hands range halves, large child cells and the cuts of
//! large batches back as [`PyramidJob`]s for the caller to schedule on any
//! thread. Descent
//! clips fragments to buffered child cells on the base grid. [`emit_cell`]
//! (in `frame::cell`, the only place zoom-space geometry exists) rescales
//! and emits per-zoom fragments, while [`emit_full_subtree`] handles a cell
//! and its descendants when the buffered cell is fully covered.
//!
//! MapLibre's `classifyRings` clamps each classified polygon at
//! [`MAX_FEATURE_RINGS`](crate::geometry::tile_geom::MAX_FEATURE_RINGS)
//! (500) and silently drops excess rings. Before encoding, a normalized
//! shape over the cap is partitioned by bisecting its buffered tile
//! rectangle. The halves share the integer cut coordinate so
//! their pieces abut under NonZero fill. The cut retains small fragments
//! because area filtering has already run. The ring-cap census measures the
//! contour limit, and `scripts/validate/earcut-oracle.mjs` gates geometry and
//! MVT encoding changes on zero deviant polygons and misattached holes in
//! every polygon layer.

use super::boolean::normalize_into;
pub(crate) use super::clip_rect::RectClipTally;
use super::clip_rect::intersect_shapes_with_rect;
use super::frame::Base;
use super::frame::cell::{CellScratch, RingCapError, emit_cell};
use super::frame::full::emit_full_tile;
use super::frame::grid::{Cell, CellRange, Grid};
use super::policy::PolygonPolicy;
use super::polygon::{
    Fragment, Normalized, PinSet, Polygon, Rect, SourcePolygonView, into_fragments, retag_empty,
};
use super::{IntEmitScratch, IntPoint};
use crate::geometry::polygon::Area;
use crate::geometry::tile_geom::GeomView;
use std::sync::Arc;

// The ocean producer's output from this engine is cached world-wide in the
// durable ocean artifact (`ocean-build`, keyed by OCEAN_POLICY_VERSION in
// src/ocean/policy.rs). A change here that alters emitted bytes reaches artifact
// consumers only through a version bump - without it, existing artifacts
// keep key-validating and every artifact-active run serves the pre-change
// geometry while all standing gates stay green.
pub(crate) struct PyramidParams<'a, const G: u8> {
    pub grid: Grid<G>,
    pub zooms: PyramidZooms<G>,
    pub policy: &'a dyn PolygonPolicy,
    pub pins: Option<&'a PinSet<Base<G>>>,
    /// Ocean supplies this ownership predicate so artifact-interior cells are
    /// pruned before geometry work. OSM leaves it unset.
    pub tile_filter: Option<&'a (dyn Fn(Cell<G>) -> bool + Sync)>,
    /// Report a full subtree as [`PyramidEmitKind::FullSubtree`] instead of
    /// one full-tile emission per descendant. Ocean sets it; OSM full fills
    /// are too rare to pay for a second path.
    pub symbolic_fills: bool,
}

/// The zooms one pyramid run works over on the `Grid<G>` base grid: roots
/// are chosen at `top` and descent stops at `bottom`, with
/// `top <= bottom <= G`. The constructor is the only check, so an ordering a
/// caller got wrong is refused where it is built rather than silently
/// emitting nothing.
///
/// The `fits i32` premises of the descent arithmetic each have a home in a
/// type: the grid bound `G <= MAX_ZOOM` is the post-monomorphization
/// assertion `Grid::VALID` (the world then spans at most `2^26` base units,
/// bounding tile sizes, buffers and shifts); in-range cell indices are
/// `Cell<G>`, minted only by checked constructors, so every buffered rect
/// endpoint sits inside the overlay engine's `2^30` interval; and shape
/// coordinates, which are unclamped and come from the input, are checked
/// by the grid's quantizers (`Unrepresentable`) before any shape exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PyramidZooms<const G: u8> {
    top: u8,
    bottom: u8,
}

impl<const G: u8> PyramidZooms<G> {
    pub(crate) const fn new(_: Grid<G>, top: u8, bottom: u8) -> Option<Self> {
        if top <= bottom && bottom <= G {
            Some(Self { top, bottom })
        } else {
            None
        }
    }

    pub(crate) const fn top(self) -> u8 {
        self.top
    }

    pub(crate) const fn bottom(self) -> u8 {
        self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PyramidEmitKind {
    Fragment,
    FullFill,
    /// Under [`PyramidParams::symbolic_fills`]: the tile and every
    /// descendant through zoom `bottom` is a full tile with the geometry
    /// given.
    FullSubtree {
        bottom: u8,
    },
}

/// Receives each emitted tile's encoded geometry. The tile travels as a
/// [`TileAddr`] rather than a bare `(z, x, y)` triple so `x` and `y`
/// cannot be swapped at a sink; no wider `TileCoord` type exists because
/// everything past the sink addresses tiles by `TileId`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TileAddr {
    pub z: u8,
    pub tx: u32,
    pub ty: u32,
}

pub(crate) type PyramidSink<'a> = &'a mut dyn FnMut(TileAddr, GeomView<'_>, PyramidEmitKind);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PyramidStats {
    /// Normalized shapes successfully partitioned at the ring cap.
    pub ring_cap_partitions: u64,
    /// Pieces produced by those partitions.
    pub ring_cap_pieces: u64,
    /// Route of every rect cut, from root placement through descent.
    pub rect_clip: RectClipTally,
    /// Owned cells found fully covered by their buffered rect, each the
    /// root of an expanded full-fill subtree.
    pub full_fill_subtrees: u64,
    /// Full-fill tiles emitted by those subtrees, roots included.
    pub full_fill_tiles: u64,
}

impl std::ops::AddAssign for PyramidStats {
    fn add_assign(&mut self, other: Self) {
        self.ring_cap_partitions += other.ring_cap_partitions;
        self.ring_cap_pieces += other.ring_cap_pieces;
        self.rect_clip += other.rect_clip;
        self.full_fill_subtrees += other.full_fill_subtrees;
        self.full_fill_tiles += other.full_fill_tiles;
    }
}

#[must_use]
pub(crate) struct PyramidEmission<T> {
    pub result: Result<T, RingCapError>,
    /// Includes completed partitions even if a later partition failed.
    pub stats: PyramidStats,
}

pub(crate) struct PyramidScratch<const G: u8> {
    pub int: IntEmitScratch,
    batch_pool: Vec<Vec<Polygon<Base<G>, Fragment>>>,
    #[cfg(debug_assertions)]
    outstanding_fragments: usize,
    pub(super) cell_scratch: CellScratch,
}

impl<const G: u8> PyramidScratch<G> {
    pub(crate) fn new() -> Self {
        Self {
            int: IntEmitScratch::new(),
            batch_pool: Vec::new(),
            #[cfg(debug_assertions)]
            outstanding_fragments: 0,
            cell_scratch: CellScratch::default(),
        }
    }

    /// Heap bytes held by the pooled buffers and their backing vectors:
    /// contours, shells and empty batches. Engine working arrays are not
    /// counted. The batch pools are not bounded; they stay small because a
    /// batch holds polygon headers, not points.
    pub(crate) fn pooled_bytes(&mut self) -> usize {
        let batches: usize = self
            .batch_pool
            .iter()
            .map(|batch| batch.capacity() * size_of::<Polygon<Base<G>, Fragment>>())
            .sum::<usize>()
            + self.batch_pool.capacity() * size_of::<Vec<Polygon<Base<G>, Fragment>>>();
        self.int.pooled_bytes() + batches + self.cell_scratch.pooled_bytes()
    }

    fn take_batch<St>(&mut self) -> Vec<Polygon<Base<G>, St>> {
        #[cfg(debug_assertions)]
        self.track_fragment();
        self.batch_pool.pop().map_or_else(Vec::new, retag_empty)
    }

    fn return_batch<St>(&mut self, mut shapes: Vec<Polygon<Base<G>, St>>) {
        #[cfg(debug_assertions)]
        {
            self.outstanding_fragments = self
                .outstanding_fragments
                .checked_sub(1)
                .expect("returning a pyramid fragment with none outstanding");
        }
        self.int.recycle_batch(&mut shapes);
        self.batch_pool.push(retag_empty(shapes));
    }

    /// A batch leaves this scratch shared by pending cut jobs; no scratch
    /// takes it back.
    #[allow(clippy::unused_self)]
    fn release_shared(&mut self) {
        #[cfg(debug_assertions)]
        {
            self.outstanding_fragments = self
                .outstanding_fragments
                .checked_sub(1)
                .expect("sharing a pyramid fragment with none outstanding");
        }
    }

    #[cfg(debug_assertions)]
    fn track_fragment(&mut self) {
        self.outstanding_fragments += 1;
    }

    // Parallel frontier fragments leave this scratch and may be recycled by
    // a different worker. All other fragment buffers must have come back.
    #[cfg(debug_assertions)]
    fn finish_fragments(&mut self, handed_off: usize) {
        assert_eq!(
            self.outstanding_fragments, handed_off,
            "pyramid fragment buffers remain checked out"
        );
        self.outstanding_fragments = 0;
    }
}

/// Runs one shape's whole pyramid on the calling thread.
///
/// OSM ways and relations emit through here and stay one serial unit of
/// work each; handing their subtrees out as jobs, as ocean pieces do, was
/// weighed and refused on measurement (2026-12-02, denmark): the slowest
/// relation emission was 39 ms and the slowest way 3.3 ms, while phase12
/// keeps the pool busy with other features. Reopen on a profile where one
/// feature's emission holds the end of the way phase or relation tail with
/// workers idle; the job runner (`run_job`) already exists for it.
pub(crate) fn emit_shape_pyramid<const G: u8>(
    shape_base: &SourcePolygonView<'_, Base<G>>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
) -> PyramidEmission<()> {
    if shape_base.outer.is_empty() {
        #[cfg(debug_assertions)]
        scratch.finish_fragments(0);
        return PyramidEmission {
            result: Ok(()),
            stats: PyramidStats::default(),
        };
    }

    let mut stats = PyramidStats::default();
    let root = prepare_root(
        normalize_root(shape_base, scratch),
        params,
        scratch,
        &mut stats,
    );
    run_inline(root, params, scratch, sink, stats)
}

pub(crate) fn emit_normalized_pyramid<const G: u8>(
    shape_base: &Polygon<Base<G>, Normalized>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
) -> PyramidEmission<()> {
    #[cfg(debug_assertions)]
    debug_assert!(super::boolean::is_nonzero_fixed_point(
        &mut scratch.int,
        shape_base
    ));
    let mut normalized = scratch.take_batch();
    normalized.push(shape_base.copy_normalized(scratch.int.overlay.contour_pool()));
    let mut stats = PyramidStats::default();
    let root = prepare_root(normalized, params, scratch, &mut stats);
    run_inline(root, params, scratch, sink, stats)
}

/// Runs a prepared root on the scratch that prepared it, every subtree on
/// this thread in depth-first order.
fn run_inline<const G: u8>(
    root: Option<PreparedRoot<G>>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
    mut stats: PyramidStats,
) -> PyramidEmission<()> {
    let result = match root {
        Some((range, fragments)) => {
            run_range(range, fragments, params, scratch, sink, &mut stats, None)
        }
        None => Ok(()),
    };
    #[cfg(debug_assertions)]
    scratch.finish_fragments(0);
    PyramidEmission { result, stats }
}

/// A subtree of one shape's pyramid that can run on any thread: a range of
/// cells at one zoom (a single cell when the range is a singleton) and the
/// shape's fragments clipped to the range's buffered rect. The fragments are
/// owned, so a job can leave the scratch that cut it.
///
/// A job's output does not depend on where or when it runs. Every cut reads
/// the batch of its parent range or cell, the same batch whether the child
/// is descended inline or handed out, and records are ordered by the sort,
/// not by emission. Running a shape as jobs therefore emits the same records
/// as running it inline.
pub(crate) struct PyramidJob<const G: u8> {
    range: CellRange<G>,
    input: JobInput<G>,
}

/// What a job starts from: fragments already cut to its range, or the
/// parent batch it still has to cut.
enum JobInput<const G: u8> {
    Ready(Vec<Polygon<Base<G>, Fragment>>),
    /// The siblings of a parent over the handoff size each cut the shared
    /// parent batch on their own job, so the cuts run in parallel instead of
    /// back to back on the parent's worker. The world low pass once cut a
    /// 1.68M-vertex piece's four children serially for about 1.6 s with the
    /// rest of the pool idle. The cut is a function of the parent batch and
    /// the rect alone, so where it runs changes no record.
    Cut {
        parent: Arc<Vec<Polygon<Base<G>, Fragment>>>,
        rect: Rect<Base<G>>,
    },
}

impl<const G: u8> PyramidJob<G> {
    /// Vertices the job starts from: its fragments, or for a pending cut the
    /// parent batch it reads. A proxy for the job's working set.
    pub(crate) fn vertex_count(&self) -> usize {
        match &self.input {
            JobInput::Ready(fragments) => shapes_vertices(fragments),
            JobInput::Cut { parent, .. } => shapes_vertices(parent),
        }
    }

    /// True while the job still covers more than one cell, so running it
    /// means bisecting a range rather than descending a cell.
    pub(crate) fn is_range(&self) -> bool {
        self.range.singleton().is_none()
    }
}

/// A child cell whose fragments exceed this many vertices is handed out as
/// its own job instead of being descended inline; range halves are always
/// handed out. Smaller cells descend inline: their subtrees are cheap enough
/// that a job would cost more in scheduling than it returns in balance. A
/// range or cell batch over this size is not cut by its own job: each owned
/// half or child is handed out as a pending cut of the shared batch.
pub(crate) const HANDOFF_CELL_VERTICES: usize = 8192;

/// Normalizes a source shape and places it on its top-zoom root range. The
/// returned job is detached from `scratch`; run it with [`run_job`] on any
/// scratch.
pub(crate) fn prepare_shape_job<const G: u8>(
    shape_base: &SourcePolygonView<'_, Base<G>>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
) -> PyramidEmission<Option<PyramidJob<G>>> {
    let mut stats = PyramidStats::default();
    let root = if shape_base.outer.is_empty() {
        None
    } else {
        prepare_root(
            normalize_root(shape_base, scratch),
            params,
            scratch,
            &mut stats,
        )
        .map(|(range, fragments)| PyramidJob {
            range,
            input: JobInput::Ready(fragments),
        })
    };
    #[cfg(debug_assertions)]
    scratch.finish_fragments(usize::from(root.is_some()));
    PyramidEmission {
        result: Ok(root),
        stats,
    }
}

/// Where a job's descent puts the subtrees it hands out.
struct Handoff<'h, const G: u8> {
    jobs: &'h mut Vec<PyramidJob<G>>,
    /// A child cell is handed out only above this many vertices.
    cell_vertices: usize,
}

/// Runs one detached job on `scratch`. Range halves, child cells over
/// `cell_vertices` (production passes [`HANDOFF_CELL_VERTICES`]), and the
/// cuts of any batch over `cell_vertices` are pushed to `jobs` instead of
/// being run here; the caller schedules them. A pending cut is made here,
/// first, on `scratch`. On error the jobs this call handed out are recycled
/// into `scratch` and removed.
///
/// Nothing in here calls back into a thread pool, so a caller may check a
/// per-worker scratch out for the duration of the call.
pub(crate) fn run_job<const G: u8>(
    job: PyramidJob<G>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
    jobs: &mut Vec<PyramidJob<G>>,
    cell_vertices: usize,
) -> PyramidEmission<()> {
    let mut stats = PyramidStats::default();
    let fragments = match job.input {
        JobInput::Ready(fragments) => {
            // Cut on another scratch (or detached from this one), now ours
            // to recycle.
            #[cfg(debug_assertions)]
            scratch.track_fragment();
            fragments
        }
        JobInput::Cut { parent, rect } => {
            let mut cut = scratch.take_batch();
            intersect_shapes_with_rect(
                &mut scratch.int,
                &parent,
                rect,
                &mut cut,
                &mut stats.rect_clip,
            );
            // The last sibling to cut frees the parent before descending.
            drop(parent);
            cut
        }
    };
    let start = jobs.len();
    let result = run_range(
        job.range,
        fragments,
        params,
        scratch,
        sink,
        &mut stats,
        Some(&mut Handoff {
            jobs: &mut *jobs,
            cell_vertices,
        }),
    );
    if result.is_err() {
        for job in jobs.drain(start..) {
            if let JobInput::Ready(fragments) = job.input {
                scratch.return_batch(fragments);
            }
        }
    }
    #[cfg(debug_assertions)]
    scratch.finish_fragments(
        jobs[start..]
            .iter()
            .filter(|job| matches!(job.input, JobInput::Ready(_)))
            .count(),
    );
    PyramidEmission { result, stats }
}

/// Hands a batch over the handoff size out as pending cuts, one per
/// `(range, rect)` target, instead of cutting it here. The batch leaves
/// `scratch` shared by those jobs and is freed by the last of them; with no
/// target it is freed now.
fn hand_out_cuts<const G: u8>(
    frag: Vec<Polygon<Base<G>, Fragment>>,
    targets: impl IntoIterator<Item = (CellRange<G>, Rect<Base<G>>)>,
    scratch: &mut PyramidScratch<G>,
    out: &mut Handoff<'_, G>,
) {
    scratch.release_shared();
    let parent = Arc::new(frag);
    for (range, rect) in targets {
        out.jobs.push(PyramidJob {
            range,
            input: JobInput::Cut {
                parent: Arc::clone(&parent),
                rect,
            },
        });
    }
}

/// Normalize a source view before it is placed on its root range.
///
/// Ocean union and exact-clip pieces arrive here already normalized
/// (`OceanSource::Normalized`) and are normalized again. Routing them
/// through `prepare_root` directly was weighed and refused: it is 68 ms of
/// ocean piece emission on denmark (2026-12-02), and a rebuilt ring's
/// second pass may restart or reorder rings, which would change the
/// durable ocean artifact and need its own world-build evidence first.
fn normalize_root<const G: u8>(
    shape_base: &SourcePolygonView<'_, Base<G>>,
    scratch: &mut PyramidScratch<G>,
) -> Vec<Polygon<Base<G>, Normalized>> {
    let mut normalized = scratch.take_batch();
    let root_shape = Polygon::copy_from_view(shape_base, scratch.int.overlay.contour_pool());
    normalize_into(&mut scratch.int, root_shape, Area::ZERO, &mut normalized);
    normalized
}

/// A root range and the shape's fragments, cut to it where needed.
type PreparedRoot<const G: u8> = (CellRange<G>, Vec<Polygon<Base<G>, Fragment>>);

/// Places a normalized batch on the cell range covering it at the top zoom.
/// None when nothing owned remains.
fn prepare_root<const G: u8>(
    normalized: Vec<Polygon<Base<G>, Normalized>>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    stats: &mut PyramidStats,
) -> Option<PreparedRoot<G>> {
    // An empty batch is the only way to have no bbox.
    let Some(bbox) = batch_bbox(&normalized) else {
        scratch.return_batch(normalized);
        return None;
    };
    let mut normalized = into_fragments(normalized);
    let grid = params.grid;
    let top = params.zooms.top();
    // MapLibre clips unshifted fills at tile edges, so a neighboring root
    // that meets the polygon only in its buffer adds no visible fill.
    let range = grid.cover(bbox, top, 0);
    if let Some(cell) = range.singleton() {
        if !cell_is_owned(cell, params) {
            scratch.return_batch(normalized);
            return None;
        }
        // Bisection will emit this root without a cut. World-clamped tile
        // indices can hide coordinates beyond the root's buffered bounds.
        let rect = grid.buffered_range_rect(range);
        if bbox.min_x() < rect.min_x()
            || bbox.max_x() > rect.max_x()
            || bbox.min_y() < rect.min_y()
            || bbox.max_y() > rect.max_y()
        {
            let mut clipped = scratch.take_batch();
            intersect_shapes_with_rect(
                &mut scratch.int,
                &normalized,
                rect,
                &mut clipped,
                &mut stats.rect_clip,
            );
            scratch.return_batch(normalized);
            normalized = clipped;
        }
    }
    if normalized.is_empty() {
        scratch.return_batch(normalized);
        return None;
    }
    Some((range, normalized))
}

/// Recursive quadrant bisection of the top-zoom cell range: cuts the shape set
/// with buffered RANGE rects, halving the longer axis each level -
/// O(V log cells) total noding instead of the O(V x cells) of clipping the
/// whole shape once per root cell. The cut identity holds because a child
/// range's buffered rect is a subset of its parent's (same buffer, subset
/// range), same argument as the per-cell descent. A singleton range is a
/// root cell and descends.
///
/// With a `handoff`, every nonempty half is handed out, so each root becomes
/// runnable as soon as its range path is cut. Without one, each half is
/// bisected and descended before the next half is cut, which visits root
/// cells in the order the earlier collect-then-descend traversal did.
fn run_range<const G: u8>(
    range: CellRange<G>,
    frag: Vec<Polygon<Base<G>, Fragment>>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
    mut handoff: Option<&mut Handoff<'_, G>>,
) -> Result<(), RingCapError> {
    if frag.is_empty() {
        scratch.return_batch(frag);
        return Ok(());
    }
    if let Some(cell) = range.singleton() {
        return descend(cell, frag, params, scratch, sink, stats, handoff);
    }
    if let Some(out) = handoff
        .as_deref_mut()
        .filter(|out| shapes_vertices(&frag) > out.cell_vertices)
    {
        let targets = range
            .bisect()
            .into_iter()
            .filter(|half| {
                half.singleton()
                    .is_none_or(|cell| cell_is_owned(cell, params))
            })
            .map(|half| (half, params.grid.buffered_range_rect(half)));
        hand_out_cuts(frag, targets, scratch, out);
        return Ok(());
    }
    let mut result = Ok(());
    for half in range.bisect() {
        if half
            .singleton()
            .is_some_and(|cell| !cell_is_owned(cell, params))
        {
            continue;
        }
        let mut half_frag = scratch.take_batch();
        intersect_shapes_with_rect(
            &mut scratch.int,
            &frag,
            params.grid.buffered_range_rect(half),
            &mut half_frag,
            &mut stats.rect_clip,
        );
        match handoff.as_deref_mut() {
            Some(out) if !half_frag.is_empty() => out.jobs.push(PyramidJob {
                range: half,
                input: JobInput::Ready(half_frag),
            }),
            _ => {
                result = run_range(
                    half,
                    half_frag,
                    params,
                    scratch,
                    sink,
                    stats,
                    handoff.as_deref_mut(),
                );
                if result.is_err() {
                    break;
                }
            }
        }
    }
    scratch.return_batch(frag);
    result
}

fn descend<const G: u8>(
    cell: Cell<G>,
    frag: Vec<Polygon<Base<G>, Fragment>>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
    mut handoff: Option<&mut Handoff<'_, G>>,
) -> Result<(), RingCapError> {
    if frag.is_empty() {
        scratch.return_batch(frag);
        return Ok(());
    }

    if !cell_is_owned(cell, params) {
        scratch.return_batch(frag);
        return Ok(());
    }

    if is_full_buffered_cell(&frag, params.grid, cell) {
        stats.full_fill_subtrees += 1;
        emit_full_subtree(cell, params, scratch, sink, stats);
        scratch.return_batch(frag);
        return Ok(());
    }

    let mut result = emit_cell(cell, &frag, params, scratch, sink, stats);
    if result.is_ok() && cell.z() < params.zooms.bottom() {
        if let Some(out) = handoff
            .as_deref_mut()
            .filter(|out| shapes_vertices(&frag) > out.cell_vertices)
        {
            let targets = cell
                .children()
                .expect("descent stays within the base grid")
                .into_iter()
                .filter(|&child| cell_is_owned(child, params))
                .map(|child| {
                    (
                        CellRange::inclusive(
                            child.z(),
                            (child.tx(), child.tx()),
                            (child.ty(), child.ty()),
                        ),
                        params.grid.buffered_rect(child),
                    )
                });
            hand_out_cuts(frag, targets, scratch, out);
            return Ok(());
        }
        for child in cell.children().expect("descent stays within the base grid") {
            // Ownership is tested before the cut: an unowned child would
            // only be clipped to be discarded on entry. Each child cuts the
            // whole parent batch on its own; batching the four cuts was
            // priced and refused (see `intersect_shapes_with_rect`).
            if !cell_is_owned(child, params) {
                continue;
            }
            let mut child_frag = scratch.take_batch();
            intersect_shapes_with_rect(
                &mut scratch.int,
                &frag,
                params.grid.buffered_rect(child),
                &mut child_frag,
                &mut stats.rect_clip,
            );
            match handoff.as_deref_mut() {
                Some(out)
                    if !child_frag.is_empty()
                        && shapes_vertices(&child_frag) > out.cell_vertices =>
                {
                    out.jobs.push(PyramidJob {
                        range: CellRange::inclusive(
                            child.z(),
                            (child.tx(), child.tx()),
                            (child.ty(), child.ty()),
                        ),
                        input: JobInput::Ready(child_frag),
                    });
                }
                _ => {
                    result = descend(
                        child,
                        child_frag,
                        params,
                        scratch,
                        sink,
                        stats,
                        handoff.as_deref_mut(),
                    );
                    if result.is_err() {
                        break;
                    }
                }
            }
        }
    }
    scratch.return_batch(frag);
    result
}

/// Emits a full buffered cell and its owned descendants as full tiles.
///
/// Without `symbolic_fills` (OSM) each owned descendant is one
/// [`PyramidEmitKind::FullFill`] emission. With it (the ocean producer) an
/// unfiltered subtree is one [`PyramidEmitKind::FullSubtree`] emission for
/// the whole subtree, and under a tile filter every owned descendant is a
/// subtree of one tile, pruned exactly where the per-tile walk prunes. OSM
/// keeps the per-tile form: measured 2026-11-29, OSM full fills are 0.015
/// percent of denmark's sort records and almost all are z14 leaves, while
/// ocean fills are about 90 percent of the world artifact build's records.
/// The `full_fill_{osm,ocean}_*` counters keep the split visible, and
/// `full_fill_tiles` counts every tile of the subtree in either form.
fn emit_full_subtree<const G: u8>(
    cell: Cell<G>,
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
) {
    if !cell_is_owned(cell, params) {
        return;
    }
    let bottom = params.zooms.bottom();
    let whole_subtree = params.symbolic_fills && params.tile_filter.is_none();
    let kind = if whole_subtree {
        stats.full_fill_tiles += full_subtree_tiles(cell.z(), bottom);
        PyramidEmitKind::FullSubtree { bottom }
    } else {
        stats.full_fill_tiles += 1;
        if params.symbolic_fills {
            PyramidEmitKind::FullSubtree { bottom: cell.z() }
        } else {
            PyramidEmitKind::FullFill
        }
    };
    emit_full_tile(
        cell.tx(),
        cell.ty(),
        &mut scratch.int,
        &mut |out_tx, out_ty, geom| {
            sink(
                TileAddr {
                    z: cell.z(),
                    tx: out_tx,
                    ty: out_ty,
                },
                geom,
                kind,
            );
        },
    );
    if !whole_subtree && cell.z() < bottom {
        for child in cell.children().expect("descent stays within the base grid") {
            emit_full_subtree(child, params, scratch, sink, stats);
        }
    }
}

/// Tiles of a full subtree rooted at zoom `z` through `bottom`, every zoom
/// counted: what the expanding walk visits without a tile filter.
pub(crate) fn full_subtree_tiles(z: u8, bottom: u8) -> u64 {
    (z..=bottom).map(|zoom| 1_u64 << (2 * (zoom - z))).sum()
}

/// Runs `f` on the geometry every full-tile emission carries, for a consumer
/// that stands a full tile in for a [`PyramidEmitKind::FullSubtree`].
pub(crate) fn with_full_tile_geometry<R>(f: impl FnOnce(GeomView<'_>) -> R) -> R {
    let mut scratch = IntEmitScratch::new();
    let mut f = Some(f);
    let mut out = None;
    emit_full_tile(0, 0, &mut scratch, &mut |_, _, geom| {
        out = f.take().map(|f| f(geom));
    });
    out.expect("full-tile synthesis emits once")
}

fn cell_is_owned<const G: u8>(cell: Cell<G>, params: &PyramidParams<'_, G>) -> bool {
    match params.tile_filter {
        Some(filter) => filter(cell),
        None => true,
    }
}

fn shapes_vertices<const G: u8>(shapes: &[Polygon<Base<G>, Fragment>]) -> usize {
    shapes.iter().map(Polygon::vertex_count).sum()
}

fn batch_bbox<const G: u8, St>(shapes: &[Polygon<Base<G>, St>]) -> Option<Rect<Base<G>>> {
    shapes.iter().map(Polygon::bbox).reduce(|a, b| {
        Rect::new(
            a.space(),
            a.min_x().min(b.min_x()),
            a.min_y().min(b.min_y()),
            a.max_x().max(b.max_x()),
            a.max_y().max(b.max_y()),
        )
    })
}

fn is_full_buffered_cell<const G: u8>(
    frag: &[Polygon<Base<G>, Fragment>],
    grid: Grid<G>,
    cell: Cell<G>,
) -> bool {
    let [polygon] = frag else {
        return false;
    };
    if !polygon.holes().is_empty() || polygon.outer().len() != 4 {
        return false;
    }
    let rect = grid.buffered_rect(cell);
    let ring = polygon.outer();
    let corners = [
        IntPoint::new(rect.min_x(), rect.min_y()),
        IntPoint::new(rect.max_x(), rect.min_y()),
        IntPoint::new(rect.max_x(), rect.max_y()),
        IntPoint::new(rect.min_x(), rect.max_y()),
    ];
    // Both directions: every ring point is a corner AND every corner is
    // present. A degenerate 4-point ring repeating a corner must not
    // classify as full - it would emit an entire subtree of full tiles
    // for a sliver.
    if !ring.iter().all(|p| corners.contains(p)) || !corners.iter().all(|c| ring.contains(c)) {
        return false;
    }
    debug_assert_eq!(polygon.bbox(), rect);
    true
}

#[cfg(test)]
mod tests {
    use super::super::frame::cell::encode_fixture;
    use super::super::space::{TILE_BUFFER_I32, TILE_EXTENT_I32, point_bbox};
    use super::super::{RawPolygonFixture as Shape, RawPolygonFixtures as Shapes};
    use crate::geometry::tile_geom::MAX_FEATURE_RINGS;

    fn tile_origin(index: u32) -> i32 {
        i32::try_from(index).expect("fixture index fits") * TILE_EXTENT_I32
    }

    fn buffered_tile_rect(tx: u32, ty: u32) -> Rect<Base<0>> {
        let (x, y) = (tile_origin(tx), tile_origin(ty));
        Rect::new(
            Grid::<0>::new().space(),
            x - TILE_BUFFER_I32,
            y - TILE_BUFFER_I32,
            x + TILE_EXTENT_I32 + TILE_BUFFER_I32,
            y + TILE_EXTENT_I32 + TILE_BUFFER_I32,
        )
    }

    fn shape_bbox(shape: &Shape) -> Option<Rect<Base<0>>> {
        point_bbox(Grid::<0>::new().space(), shape.iter().flatten())
    }

    fn cell_job<const G: u8>(cell: Cell<G>, raw: Shapes) -> PyramidJob<G> {
        let normalized = raw
            .into_iter()
            .map(|raw| Polygon::from_cleaned(Grid::<G>::new().space(), raw))
            .collect();
        PyramidJob {
            range: CellRange::inclusive(cell.z(), (cell.tx(), cell.tx()), (cell.ty(), cell.ty())),
            input: JobInput::Ready(into_fragments(normalized)),
        }
    }

    #[derive(Default)]
    struct QueueRun {
        stats: PyramidStats,
        /// Jobs handed out after the first: multi-cell ranges, root cells
        /// (singleton range halves) and child cells below the root zoom.
        ranges: usize,
        roots: usize,
        cells: usize,
        /// Of those, jobs that started by cutting a shared parent batch.
        cuts: usize,
    }

    /// Runs `job` and everything it hands out on `scratch`, as one worker
    /// draining the job tree would.
    fn run_queue<const G: u8>(
        job: PyramidJob<G>,
        params: &PyramidParams<'_, G>,
        scratch: &mut PyramidScratch<G>,
        sink: PyramidSink<'_>,
        cell_vertices: usize,
    ) -> QueueRun {
        let mut queue = vec![job];
        let mut run = QueueRun::default();
        let mut first = true;
        while let Some(job) = queue.pop() {
            if !first {
                match job.range.singleton() {
                    None => run.ranges += 1,
                    Some(cell) if cell.z() == params.zooms.top() => run.roots += 1,
                    Some(_) => run.cells += 1,
                }
                run.cuts += usize::from(matches!(job.input, JobInput::Cut { .. }));
            }
            first = false;
            let emission = run_job(job, params, scratch, &mut *sink, &mut queue, cell_vertices);
            emission.result.expect("job emits");
            run.stats += emission.stats;
        }
        run
    }

    use super::super::Contour;
    use super::super::boolean::{intersect_rect, normalize};
    use super::super::polygon::{Normalized, Pinned, PinnedRings};
    use super::super::ring::{point_in_contour, signed_area_2x};
    use super::super::space::rescale_shape;
    use super::super::test_support::{fixture, p, shape, xor_shapes_area};
    use super::*;
    use crate::geometry::polygon::{self, RingOrientation};
    use crate::geometry::projection::Point;
    use crate::test_support::next_random;
    use crate::test_support::polygon_rings;
    use std::collections::BTreeMap;

    use crate::geometry::poly::policy::{Simplify, ZoomPolicy};
    use crate::geometry::polygon::ExtentUnits;

    const fn dp_policy(tol: i64, min_area: Area) -> ZoomPolicy {
        ZoomPolicy {
            simplify: if tol == 0 {
                Simplify::None
            } else {
                Simplify::Dp {
                    tol: ExtentUnits::new(tol),
                }
            },
            min_area,
            thin_window: tol > 2,
            convex_fast_path: tol > 0,
        }
    }

    fn params<const TOL: i64, const G: u8>(z_top: u8, z_bottom: u8) -> PyramidParams<'static, G> {
        let grid = Grid::new();
        PyramidParams {
            grid,
            zooms: PyramidZooms::new(grid, z_top, z_bottom).expect("test pyramid zooms"),
            policy: &const { dp_policy(TOL, Area::ZERO) },
            pins: None,
            tile_filter: None,
            symbolic_fills: false,
        }
    }

    fn property_below(state: &mut u64, upper: u32) -> u32 {
        u32::try_from(next_random(state) % u64::from(upper)).expect("bounded random value fits u32")
    }

    fn property_ring(points: &[(u32, u32)], reverse: bool) -> Vec<Point> {
        let mut ring: Vec<_> = points
            .iter()
            .map(|&(x, y)| Point {
                x: (4096.0 + f64::from(x)) / 16_384.0,
                y: (4096.0 + f64::from(y)) / 16_384.0,
            })
            .collect();
        if reverse {
            ring.reverse();
        }
        ring
    }

    fn random_quantized_polygon(state: &mut u64, hole_count: usize) -> Shape {
        const GRID_SIDE: u32 = 24;
        let min_x = 300 + property_below(state, 160);
        let min_y = 300 + property_below(state, 160);
        let max_x = 3796 - property_below(state, 160);
        let max_y = 3796 - property_below(state, 160);
        let cut = 80 + property_below(state, 100);
        let outer = property_ring(
            &[
                (min_x + cut, min_y),
                (max_x - cut, min_y),
                (max_x, min_y + cut),
                (max_x, max_y - cut),
                (max_x - cut, max_y),
                (min_x + cut, max_y),
                (min_x, max_y - cut),
                (min_x, min_y + cut),
            ],
            next_random(state) & 1 != 0,
        );

        let safe_min_x = min_x + 2 * cut;
        let safe_min_y = min_y + 2 * cut;
        let safe_max_x = max_x - 2 * cut;
        let safe_max_y = max_y - 2 * cut;
        let slot_width = (safe_max_x - safe_min_x) / GRID_SIDE;
        let slot_height = (safe_max_y - safe_min_y) / GRID_SIDE;
        let mut slots: Vec<u32> = (0..GRID_SIDE * GRID_SIDE).collect();
        for index in (1..slots.len()).rev() {
            let range = u64::try_from(index).expect("slot index fits u64") + 1;
            let swap = usize::try_from(next_random(state) % range).expect("slot index fits usize");
            slots.swap(index, swap);
        }

        let mut holes = Vec::with_capacity(hole_count);
        for slot in slots.into_iter().take(hole_count) {
            let slot_x = slot % GRID_SIDE;
            let slot_y = slot / GRID_SIDE;
            let x0 = safe_min_x
                + slot_x * slot_width
                + slot_width / 4
                + property_below(state, (slot_width / 8).max(1));
            let y0 = safe_min_y
                + slot_y * slot_height
                + slot_height / 4
                + property_below(state, (slot_height / 8).max(1));
            let width = slot_width / 3 + property_below(state, (slot_width / 8).max(1));
            let height = slot_height / 3 + property_below(state, (slot_height / 8).max(1));
            holes.push(property_ring(
                &[
                    (x0, y0),
                    (x0 + width, y0),
                    (x0 + width, y0 + height),
                    (x0, y0 + height),
                ],
                next_random(state) & 1 != 0,
            ));
        }

        Grid::<PROPERTY_GRID>::new()
            .quantize_ocean(&outer, &holes)
            .expect("valid property polygon")
            .into_storage()
    }

    /// The property suite quantizes at grid zoom 6 and emits z0-z6, so every
    /// zoom coarser than the grid (z0-z5) goes through a nonzero pinned rescale. The
    /// generator keeps its shapes inside the z2 tile (1, 1), which bounds the
    /// descent to that tile's subtree: 256 cells at z6.
    const PROPERTY_GRID: u8 = 6;

    fn decoded_contour(ring: &[(i32, i32)]) -> Vec<IntPoint> {
        ring.iter().map(|&(x, y)| p(x, y)).collect()
    }

    fn collect_emissions<const G: u8>(
        shape: &SourcePolygonView<'_, Base<G>>,
        params: &PyramidParams<'_, G>,
    ) -> Vec<(TileAddr, Vec<u32>)> {
        let mut scratch = PyramidScratch::new();
        let mut emitted = Vec::new();
        emit_shape_pyramid(shape, params, &mut scratch, &mut |cell, geom, _| {
            emitted.push((cell, crate::test_support::view_words(geom)));
        })
        .result
        .expect("emission succeeds");
        emitted
    }

    #[test]
    fn seeded_quantized_pyramids_decode_with_polygon_ring_invariants() {
        // Every tolerance below, at, and above WINDOW_DP_TOL, crossed with
        // min-area off and on, is scheduled explicitly rather than sampled.
        // The ring invariants hold for any parameters because emit_cell
        // normalizes after rescale and simplification; the every-zoom-emits
        // check is a fixture property instead, true because the generator's
        // outer stays several hundred units wide at z0, far above these
        // tolerances and this area threshold.
        const TOLERANCES: [i64; 4] = [0, 2, 4, 16];
        const MIN_AREAS: [u64; 2] = [0, 16];
        const OVER_CAP_CASE: usize = 24;
        let mut seed = 0xbb67_ae85_84ca_a73b;

        for case in 0..=OVER_CAP_CASE {
            // The over-cap case runs at zero tolerance and area so no hole
            // can be dropped below the cap before the partition sees it.
            let (tol, area) = if case == OVER_CAP_CASE {
                (0, 0)
            } else {
                (
                    TOLERANCES[case % TOLERANCES.len()],
                    MIN_AREAS[(case / TOLERANCES.len()) % MIN_AREAS.len()],
                )
            };
            let policy = dp_policy(tol, Area::from_u64(area));
            let params = PyramidParams {
                grid: Grid::<PROPERTY_GRID>::new(),
                zooms: PyramidZooms::new(Grid::new(), 0, PROPERTY_GRID)
                    .expect("test pyramid zooms"),
                policy: &policy,
                pins: None,
                tile_filter: None,
                symbolic_fills: false,
            };
            let hole_count = if case == OVER_CAP_CASE {
                501
            } else {
                usize::try_from(property_below(&mut seed, 25)).expect("hole count fits usize")
            };
            let shape_base = random_quantized_polygon(&mut seed, hole_count);
            assert!(!shape_base.is_empty(), "case {case} quantizes to a polygon");
            assert!(
                polygon::ring_orientation(signed_area_2x(&shape_base[0]))
                    == Some(RingOrientation::Positive),
                "case {case} puts a positive outer in slot zero"
            );
            for hole in &shape_base[1..] {
                assert_eq!(
                    polygon::ring_orientation(signed_area_2x(hole)),
                    Some(RingOrientation::Negative),
                    "case {case} hole winding"
                );
                assert!(
                    hole.iter()
                        .all(|point| point_in_contour(point.x, point.y, &shape_base[0])),
                    "case {case} quantized hole remains inside its outer"
                );
            }

            let shape_base = fixture(params.grid.space(), shape_base).expect("generated outer");
            let emitted = collect_emissions(&shape_base.source_view(), &params);
            for z in 0..=PROPERTY_GRID {
                assert!(
                    emitted.iter().any(|(cell, _)| cell.z == z),
                    "case {case} emits polygon geometry at z{z}"
                );
            }
            if case == OVER_CAP_CASE {
                // The shape lies inside one z2 tile, so every hole reaches a
                // single z2 cell; more than one geometry there is the ring-cap
                // partition, not ordinary tile subdivision.
                let z2: Vec<_> = emitted.iter().filter(|(cell, _)| cell.z == 2).collect();
                assert!(
                    z2.iter().all(|(cell, _)| (cell.tx, cell.ty) == (1, 1)),
                    "over-cap input stays in z2 tile 1/1"
                );
                assert!(z2.len() > 1, "over-cap input is partitioned at z2");
            }

            for (_, geometry) in emitted {
                let rings = polygon_rings(&geometry);
                assert!(!rings.is_empty(), "case {case} decodes polygon rings");
                assert!(
                    rings.len() <= MAX_FEATURE_RINGS,
                    "case {case} emitted {} rings, over the {MAX_FEATURE_RINGS} cap",
                    rings.len()
                );
                let outer = decoded_contour(&rings[0]);
                assert!(
                    polygon::ring_orientation(signed_area_2x(&outer))
                        == Some(RingOrientation::Positive),
                    "case {case} has a positive outer in decoded slot zero"
                );
                for hole in &rings[1..] {
                    let hole = decoded_contour(hole);
                    assert!(
                        polygon::ring_orientation(signed_area_2x(&hole))
                            == Some(RingOrientation::Negative),
                        "case {case} decoded hole winding"
                    );
                    assert!(
                        hole.iter()
                            .all(|point| point_in_contour(point.x, point.y, &outer)),
                        "case {case} decoded hole remains inside its outer"
                    );
                }
            }
        }
    }

    #[test]
    fn contained_hole_surviving_a_collapsed_outer_emits_nothing() {
        // At shift 4 the outer rounds to (0,0), (4,4), (4,4) and dies while
        // the strictly contained hole rounds to the valid triangle (2,2),
        // (2,3), (3,3). The hole must not be promoted into slot 0. Both rings
        // are translated by a multiple of 16, which leaves the rounding
        // unchanged, into the interior of z2 tile 1/1 at grid zoom 6.
        const OFFSET: i32 = 16 * 6000;
        let at = |points: &[(i32, i32)]| -> Vec<(i32, i32)> {
            points
                .iter()
                .map(|&(x, y)| (x + OFFSET, y + OFFSET))
                .collect()
        };
        let outer = at(&[(0, 0), (64, 64), (64, 71)]);
        let hole = at(&[(38, 39), (39, 41), (41, 42)]);
        let shape = shape(&outer, &[hole.as_slice()]);
        assert_eq!(
            polygon::ring_orientation(signed_area_2x(&shape[0])),
            Some(RingOrientation::Positive)
        );
        assert_eq!(
            polygon::ring_orientation(signed_area_2x(&shape[1])),
            Some(RingOrientation::Negative)
        );
        assert!(
            shape[1]
                .iter()
                .all(|point| point_in_contour(point.x, point.y, &shape[0]))
        );

        let emitted = collect_pyramid(&shape, &params::<0, PROPERTY_GRID>(0, PROPERTY_GRID));
        assert!(
            emitted.keys().all(|&(z, _, _)| z > 2),
            "a collapsed outer emits nothing at or above z2"
        );
        assert!(
            emitted.keys().any(|&(z, _, _)| z == PROPERTY_GRID),
            "the unrescaled shape still emits at grid zoom"
        );
    }

    fn collect_pyramid<const G: u8>(
        shape: &Shape,
        params: &PyramidParams<'_, G>,
    ) -> BTreeMap<(u8, u32, u32), Vec<u32>> {
        let Some(shape) = fixture(params.grid.space(), shape.clone()) else {
            return BTreeMap::new();
        };
        let mut scratch = PyramidScratch::new();
        let mut out = BTreeMap::new();
        emit_shape_pyramid(
            &shape.source_view(),
            params,
            &mut scratch,
            &mut |TileAddr { z, tx, ty }, geom, _kind| {
                out.entry((z, tx, ty))
                    .or_insert_with(Vec::new)
                    .extend_from_slice(&crate::test_support::view_words(geom));
            },
        )
        .result
        .expect("emission succeeds");
        out
    }

    #[test]
    fn pyramid_window_thinning_keeps_source_junctions_on_both_grids() {
        let junction = (1025, 2049);
        let source = shape(
            &[(128, 512), (2048, 512), (2048, 2048), junction, (128, 2048)],
            &[],
        );
        let mut pins = PinSet::default();
        let mut masks = PinnedRings::default();
        let typed = fixture(Grid::<1>::new().space(), source.clone()).expect("outer");
        let pinned = Pinned::fill(typed, &mut masks, |_, ring, flags| {
            flags.extend(ring.iter().map(|p| (p.x, p.y) == junction));
        });
        pins.extend_from_pinned(&pinned);

        for (z, expected) in [(0, (513, 1025)), (1, junction)] {
            let key = (z, 0, 0);
            let unpinned = params::<16, 1>(z, z);
            let plain = collect_pyramid(&source, &unpinned);
            assert!(!polygon_rings(&plain[&key])[0].contains(&expected));

            let pinned = PyramidParams {
                pins: Some(&pins),
                ..unpinned
            };
            let protected = collect_pyramid(&source, &pinned);
            assert!(polygon_rings(&protected[&key])[0].contains(&expected));
        }
    }

    fn collect_direct<const G: u8>(
        shape_base: &Shape,
        params: &PyramidParams<'_, G>,
    ) -> BTreeMap<(u8, u32, u32), Vec<u32>> {
        let mut scratch = IntEmitScratch::new();
        let mut out = BTreeMap::new();
        for z in params.zooms.top()..=params.zooms.bottom() {
            let shift = params.grid.shift(z);
            let Some(shape_z) = rescale_shape(shape_base, shift) else {
                continue;
            };
            let normalized = normalize(shape_z, params.policy.at(z).min_area);
            for shape in &normalized {
                let Some(bb) = shape_bbox(shape) else {
                    continue;
                };
                let index = |coordinate: i32| {
                    u32::try_from(coordinate.div_euclid(TILE_EXTENT_I32).max(0))
                        .expect("nonnegative")
                        .min((1 << z) - 1)
                };
                let (tx_min, tx_max, ty_min, ty_max) = (
                    index(bb.min_x()),
                    index(bb.max_x()),
                    index(bb.min_y()),
                    index(bb.max_y()),
                );
                for ty in ty_min..=ty_max {
                    for tx in tx_min..=tx_max {
                        let clipped = intersect_rect(shape, buffered_tile_rect(tx, ty), Area::ZERO);
                        for tile_shape in clipped {
                            if is_full_zoom_tile_shape(&tile_shape, tx, ty) {
                                emit_full_tile(
                                    tx,
                                    ty,
                                    &mut scratch,
                                    &mut |out_tx, out_ty, geom| {
                                        out.entry((z, out_tx, out_ty))
                                            .or_insert_with(Vec::new)
                                            .extend_from_slice(&crate::test_support::view_words(
                                                geom,
                                            ));
                                    },
                                );
                            } else {
                                encode_fixture(
                                    &tile_shape,
                                    tx,
                                    ty,
                                    &mut scratch,
                                    &mut |out_tx, out_ty, geom| {
                                        out.entry((z, out_tx, out_ty))
                                            .or_insert_with(Vec::new)
                                            .extend_from_slice(&crate::test_support::view_words(
                                                geom,
                                            ));
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn is_full_zoom_tile_shape(shape: &Shape, tx: u32, ty: u32) -> bool {
        if shape.len() != 1 || shape[0].len() != 4 {
            return false;
        }
        let rect = buffered_tile_rect(tx, ty);
        let corners = [
            p(rect.min_x(), rect.min_y()),
            p(rect.max_x(), rect.min_y()),
            p(rect.max_x(), rect.max_y()),
            p(rect.min_x(), rect.max_y()),
        ];
        shape[0].iter().all(|point| corners.contains(point))
    }

    #[test]
    fn cut_identity_dp_tol_0_geometry_equivalence_reference() {
        // Landing 1 asserted byte identity against the boolean reference;
        // the Landing 3 splitter keeps the same geometry but not the same
        // bytes (snap-rounded crossings, retained collinear cut-line
        // vertices, verbatim identity-tier clones). The cut identity is
        // therefore pinned as per-tile geometric equivalence: same tile
        // set, XOR-empty decoded geometry per tile.
        let outer = [(900, 900), (13500, 900), (13500, 13200), (900, 13200)];
        let inner = [(5200, 5200), (5200, 7200), (7200, 7200), (7200, 5200)];
        let shape = shape(&outer, &[&inner]);
        let params = params::<0, 2>(0, 2);
        let got = collect_pyramid(&shape, &params);
        let expected = collect_direct(&shape, &params);
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>(),
            "tile sets differ"
        );
        let mut scratch = IntEmitScratch::new();
        for (key, got_geom) in &got {
            let window = Rect::new(
                Grid::<0>::new().space(),
                i32::MIN / 4,
                i32::MIN / 4,
                i32::MAX / 4,
                i32::MAX / 4,
            );
            let one_got: BTreeMap<(u8, u32, u32), Vec<u32>> =
                BTreeMap::from([(*key, got_geom.clone())]);
            let one_exp: BTreeMap<(u8, u32, u32), Vec<u32>> =
                BTreeMap::from([(*key, expected[key].clone())]);
            let got_shapes = commands_to_window_shapes(&one_got, window, &mut scratch);
            let exp_shapes = commands_to_window_shapes(&one_exp, window, &mut scratch);
            assert!(
                xor_shapes_empty(&got_shapes, &exp_shapes),
                "geometry diverges at {key:?}"
            );
        }
    }

    #[test]
    fn full_subtree_shortcut_emits_full_tile_record_set() {
        let params = params::<0, 2>(0, 2);
        let rect = Grid::<2>::new().buffered_rect(Grid::new().cell(0, 0, 0).expect("fixture cell"));
        let full: Shape = vec![vec![
            p(rect.min_x(), rect.min_y()),
            p(rect.max_x(), rect.min_y()),
            p(rect.max_x(), rect.max_y()),
            p(rect.min_x(), rect.max_y()),
        ]];

        let got = collect_pyramid(&full, &params);
        let mut expected = BTreeMap::new();
        let mut scratch = IntEmitScratch::new();
        for z in 0..=2 {
            let scale = 1_u32 << u32::from(z);
            for ty in 0..scale {
                for tx in 0..scale {
                    emit_full_tile(tx, ty, &mut scratch, &mut |out_tx, out_ty, geom| {
                        expected.insert((z, out_tx, out_ty), crate::test_support::view_words(geom));
                    });
                }
            }
        }
        assert_eq!(got, expected);
    }

    #[test]
    fn seam_window_dp_tol_16_xor_empty_for_shared_window() {
        let params = params::<16, 1>(1, 1);
        let source = shape(
            &[
                (3300, 600),
                (4850, 3500),
                (4620, 3650),
                (4230, 2450),
                (4090, 2520),
                (3970, 2380),
                (3650, 800),
            ],
            &[],
        );
        let mut int = IntEmitScratch::new();
        let left_frag = intersect_rect(
            &source,
            Grid::<1>::new().buffered_rect(Grid::new().cell(1, 0, 0).expect("fixture cell")),
            Area::ZERO,
        );
        let right_frag = intersect_rect(
            &source,
            Grid::<1>::new().buffered_rect(Grid::new().cell(1, 1, 0).expect("fixture cell")),
            Area::ZERO,
        );

        let mut left = BTreeMap::new();
        let mut right = BTreeMap::new();
        let mut ps = PyramidScratch::new();
        run_queue(
            cell_job(
                Grid::<1>::new().cell(1, 0, 0).expect("fixture cell"),
                left_frag,
            ),
            &params,
            &mut ps,
            &mut |TileAddr { z, tx, ty }, geom, _kind| {
                left.insert((z, tx, ty), crate::test_support::view_words(geom));
            },
            HANDOFF_CELL_VERTICES,
        );
        run_queue(
            cell_job(
                Grid::<1>::new().cell(1, 1, 0).expect("fixture cell"),
                right_frag,
            ),
            &params,
            &mut ps,
            &mut |TileAddr { z, tx, ty }, geom, _kind| {
                right.insert((z, tx, ty), crate::test_support::view_words(geom));
            },
            HANDOFF_CELL_VERTICES,
        );

        let window = Rect::new(
            Grid::<0>::new().space(),
            4096 - 128,
            -128,
            4096 + 128,
            4096 + 128,
        );
        let left_shapes = commands_to_window_shapes(&left, window, &mut int);
        let right_shapes = commands_to_window_shapes(&right, window, &mut int);
        // Window thinning bounds cross-side seam drift to the 2-unit strip
        // tolerance instead of zero: budget the XOR at 2 units times the
        // window height per side.
        let budget =
            2 * 2 * u128::try_from(window.max_y() - window.min_y()).expect("window height");
        let xor_area = xor_shapes_area(&left_shapes, &right_shapes);
        assert!(
            xor_area <= budget,
            "seam window drift {xor_area} exceeds budget {budget}"
        );
    }

    #[test]
    fn seam_window_vw_xor_empty_for_shared_window() {
        // Clone of the DP seam test with the Visvalingam simplifier: the
        // edge-window pins are never removed under either simplifier, so the
        // shared seam vertices are identical on both sides and the tol-2
        // window thinning applies equally. Cross-side drift stays inside the
        // same 2-unit-per-side budget.
        let mut params = params::<16, 1>(1, 1);
        params.policy = &const {
            ZoomPolicy {
                simplify: Simplify::Vw {
                    area_2x: ExtentUnits::new(16).squared_area_2x(),
                },
                ..dp_policy(16, Area::ZERO)
            }
        };
        let source = shape(
            &[
                (3300, 600),
                (4850, 3500),
                (4620, 3650),
                (4230, 2450),
                (4090, 2520),
                (3970, 2380),
                (3650, 800),
            ],
            &[],
        );
        let mut int = IntEmitScratch::new();
        let left_frag = intersect_rect(
            &source,
            Grid::<1>::new().buffered_rect(Grid::new().cell(1, 0, 0).expect("fixture cell")),
            Area::ZERO,
        );
        let right_frag = intersect_rect(
            &source,
            Grid::<1>::new().buffered_rect(Grid::new().cell(1, 1, 0).expect("fixture cell")),
            Area::ZERO,
        );

        let mut left = BTreeMap::new();
        let mut right = BTreeMap::new();
        let mut ps = PyramidScratch::new();
        run_queue(
            cell_job(
                Grid::<1>::new().cell(1, 0, 0).expect("fixture cell"),
                left_frag,
            ),
            &params,
            &mut ps,
            &mut |TileAddr { z, tx, ty }, geom, _kind| {
                left.insert((z, tx, ty), crate::test_support::view_words(geom));
            },
            HANDOFF_CELL_VERTICES,
        );
        run_queue(
            cell_job(
                Grid::<1>::new().cell(1, 1, 0).expect("fixture cell"),
                right_frag,
            ),
            &params,
            &mut ps,
            &mut |TileAddr { z, tx, ty }, geom, _kind| {
                right.insert((z, tx, ty), crate::test_support::view_words(geom));
            },
            HANDOFF_CELL_VERTICES,
        );

        let window = Rect::new(
            Grid::<0>::new().space(),
            4096 - 128,
            -128,
            4096 + 128,
            4096 + 128,
        );
        let left_shapes = commands_to_window_shapes(&left, window, &mut int);
        let right_shapes = commands_to_window_shapes(&right, window, &mut int);
        let budget =
            2 * 2 * u128::try_from(window.max_y() - window.min_y()).expect("window height");
        let xor_area = xor_shapes_area(&left_shapes, &right_shapes);
        assert!(
            xor_area <= budget,
            "seam window drift {xor_area} exceeds budget {budget}"
        );
    }

    type RecordSet = Vec<((u8, u32, u32), Vec<u32>, bool)>;

    /// Emits `source` inline and again as a job tree - prepared on one
    /// scratch, every job run on a second - and asserts both emit the same
    /// records and stats. Returns the inline stats and the job-tree counts.
    fn assert_jobs_match_inline<const G: u8>(
        source: &SourcePolygonView<'_, Base<G>>,
        params: &PyramidParams<'_, G>,
        cell_vertices: usize,
    ) -> (PyramidStats, QueueRun) {
        fn collect(
            records: &mut RecordSet,
        ) -> impl FnMut(TileAddr, GeomView<'_>, PyramidEmitKind) + '_ {
            move |TileAddr { z, tx, ty }, geom, kind| {
                records.push((
                    (z, tx, ty),
                    crate::test_support::view_words(geom),
                    kind == PyramidEmitKind::FullFill,
                ));
            }
        }
        let mut inline_records = Vec::new();
        let inline = emit_shape_pyramid(
            source,
            params,
            &mut PyramidScratch::new(),
            &mut collect(&mut inline_records),
        );
        inline.result.expect("inline emission succeeds");

        let mut job_records = Vec::new();
        let mut prep_scratch = PyramidScratch::new();
        let prepared = prepare_shape_job(source, params, &mut prep_scratch);
        let root = prepared
            .result
            .expect("preparation succeeds")
            .expect("the shape has an owned root");
        let mut worker_scratch = PyramidScratch::new();
        let mut run = run_queue(
            root,
            params,
            &mut worker_scratch,
            &mut collect(&mut job_records),
            cell_vertices,
        );
        run.stats += prepared.stats;
        assert!(
            !worker_scratch.batch_pool.is_empty(),
            "the worker recycles foreign fragments"
        );

        // Inline order is depth-first; the job tree runs in queue order.
        // The sort orders records, so compare them as a multiset.
        inline_records.sort();
        job_records.sort();
        assert_eq!(job_records, inline_records);
        assert_eq!(run.stats, inline.stats);
        (inline.stats, run)
    }

    #[test]
    fn ring_cap_stats_match_inline_and_job_traversals() {
        let source = Polygon::<Base<1>, Normalized>::from_cleaned(
            Grid::<1>::new().space(),
            super::super::frame::cell::holed_fixture(600),
        );
        let (stats, run) =
            assert_jobs_match_inline(&source.source_view(), &params::<0, 1>(0, 1), 0);
        assert_eq!(stats.ring_cap_partitions, 2);
        assert_eq!(stats.ring_cap_pieces, 4);
        // The z0 root takes no cut; its four z1 children each cut the shape.
        assert!(stats.rect_clip.visits() >= 4);
        assert!(run.cells > 0, "child cells were handed out");
        assert!(run.cuts > 0, "sibling cuts were handed out");
    }

    #[test]
    fn range_and_cell_handoffs_emit_the_inline_records() {
        // Spans the 2x2 z1 roots of a z2 grid, so root placement bisects a
        // range and every half is handed out; a notch keeps the shape from
        // filling whole cells.
        let source = shape(
            &[
                (300, 300),
                (15800, 300),
                (15800, 15800),
                (9000, 15800),
                (8100, 7000),
                (7200, 15800),
                (300, 15800),
            ],
            &[],
        );
        let typed = fixture(Grid::<2>::new().space(), source).expect("outer");
        let (_, run) = assert_jobs_match_inline(&typed.source_view(), &params::<0, 2>(1, 2), 0);
        assert!(run.ranges > 0, "range halves were handed out");
        assert_eq!(run.roots, 4, "every root was handed out");
        assert!(run.cells > 0, "child cells were handed out");
        // Every batch is over a zero bound, so every half and child is a
        // pending cut of its parent's shared batch.
        assert_eq!(run.cuts, run.ranges + run.roots + run.cells);
        // At the production size this shape's cells stay inline and its
        // range halves are cut by the job that bisects them.
        let (_, run) = assert_jobs_match_inline(
            &typed.source_view(),
            &params::<0, 2>(1, 2),
            HANDOFF_CELL_VERTICES,
        );
        assert_eq!(run.cells, 0);
        assert_eq!(run.cuts, 0);
    }

    #[test]
    fn unowned_children_are_pruned_before_their_cut() {
        let source = shape(&[(128, 128), (3968, 128), (3968, 3968), (128, 3968)], &[]);
        let owned = |cell: Cell<2>| cell.z() < 2 || cell.tx() == 0;
        let open = params::<0, 2>(0, 2);
        let filtered = PyramidParams {
            tile_filter: Some(&owned),
            ..params::<0, 2>(0, 2)
        };
        let typed = fixture(open.grid.space(), source.clone()).expect("outer");
        let run = |params: &PyramidParams<'_, 2>| {
            let mut scratch = PyramidScratch::new();
            let mut out = BTreeMap::new();
            let emission = emit_shape_pyramid(
                &typed.source_view(),
                params,
                &mut scratch,
                &mut |TileAddr { z, tx, ty }, geom, _kind| {
                    out.entry((z, tx, ty))
                        .or_insert_with(Vec::new)
                        .extend_from_slice(&crate::test_support::view_words(geom));
                },
            );
            emission.result.expect("emission succeeds");
            (out, emission.stats.rect_clip.visits())
        };
        let (all, all_cuts) = run(&open);
        let (some, some_cuts) = run(&filtered);
        let expected: BTreeMap<_, _> = all
            .into_iter()
            .filter(|&((z, tx, _), _)| z < 2 || tx == 0)
            .collect();
        assert_eq!(some, expected, "pruning changes no owned tile");
        assert!(some_cuts < all_cuts, "unowned children take no cut");
        // Handed out as pending cuts, unowned children are pruned the same
        // way: the job tree matches the inline records and cut tally.
        let (_, run) = assert_jobs_match_inline(&typed.source_view(), &filtered, 0);
        assert!(run.cuts > 0, "sibling cuts were handed out");
        assert_eq!(run.stats.rect_clip.visits(), some_cuts);
    }

    #[test]
    fn empty_pruning_emits_nothing() {
        let params = params::<0, 2>(0, 2);
        let got = collect_pyramid(&Vec::new(), &params);
        assert!(got.is_empty());
    }

    #[test]
    fn singleton_world_edge_root_clips_before_emission() {
        let source = shape(&[(-600, 500), (700, 500), (700, 1400), (-600, 1400)], &[]);
        let emitted = collect_pyramid(&source, &params::<0, 2>(1, 1));
        assert_eq!(emitted.len(), 1);
        let rings = polygon_rings(&emitted[&(1, 0, 0)]);
        assert_eq!(rings.len(), 1);
        assert_eq!(
            shape_bbox(&vec![decoded_contour(&rings[0])]),
            Some(Rect::new(Grid::<0>::new().space(), -128, 250, 350, 700)),
        );
    }

    #[test]
    fn contained_singleton_root_preserves_fragment_and_root_selection() {
        // The next root's buffer reaches the polygon, but its tile does not.
        let source = shape(&[(7800, 500), (8100, 500), (8100, 1400), (7800, 1400)], &[]);
        let mut scratch = PyramidScratch::new();
        let typed = fixture(Grid::<2>::new().space(), source.clone()).expect("outer");
        let prepared = prepare_shape_job(&typed.source_view(), &params::<0, 2>(1, 1), &mut scratch);
        // A contained singleton root takes no cut.
        assert_eq!(prepared.stats.rect_clip.visits(), 0);
        let root = prepared
            .result
            .expect("preparation succeeds")
            .expect("one owned root");
        // The uncut root keeps the normal-form certificate of its perfect
        // single-contour normalization.
        let JobInput::Ready(fragments) = &root.input else {
            panic!("a prepared root is cut by its preparation");
        };
        let frag: Vec<_> = fragments
            .iter()
            .map(|p| (p.is_normal_form(), p.clone().into_storage()))
            .collect();
        assert_eq!(
            (root.range.singleton(), frag),
            (
                Some(Grid::<2>::new().cell(1, 0, 0).expect("fixture cell")),
                normalize(source, Area::ZERO)
                    .into_iter()
                    .map(|raw| (true, raw))
                    .collect::<Vec<_>>(),
            ),
        );
    }

    #[test]
    fn world_edge_cell_rects_extend_and_clamp_edge_cells() {
        let rect = Grid::<2>::new().buffered_rect(Grid::new().cell(1, 0, 0).expect("fixture cell"));
        assert!(rect.min_x() < 0);
        assert!(rect.min_y() < 0);
        let max_rect =
            Grid::<2>::new().buffered_rect(Grid::new().cell(1, 1, 1).expect("fixture cell"));
        assert!(max_rect.max_x() > 1_i32 << 14);
        assert!(max_rect.max_y() > 1_i32 << 14);

        let source = shape(&[(-80, 500), (700, 500), (700, 1400), (-80, 1400)], &[]);
        let params = params::<0, 2>(1, 1);
        let got = collect_pyramid(&source, &params);
        assert!(!got.is_empty());
        assert!(got.keys().all(|&(_, tx, ty)| tx == 0 && ty == 0));
    }

    fn commands_to_window_shapes(
        records: &BTreeMap<(u8, u32, u32), Vec<u32>>,
        window: Rect<Base<0>>,
        scratch: &mut IntEmitScratch,
    ) -> Shapes {
        let mut out = Vec::new();
        for (&(_z, tx, ty), geom) in records {
            let ox = tile_origin(tx);
            let oy = tile_origin(ty);
            let rings = polygon_rings(geom);
            if rings.is_empty() {
                continue;
            }
            let mut tile_shape = Vec::with_capacity(rings.len());
            for ring in rings {
                let mut contour: Contour =
                    ring.into_iter().map(|(x, y)| p(x + ox, y + oy)).collect();
                if contour.first() == contour.last() {
                    contour.pop();
                }
                tile_shape.push(contour);
            }
            for normalized in normalize(tile_shape, Area::ZERO) {
                let mut clipped = Vec::new();
                let normalized = fixture(window.space(), normalized).expect("normalized outer");
                super::super::boolean::intersect_rect_into(
                    scratch,
                    &normalized,
                    window,
                    Area::ZERO,
                    &mut clipped,
                );
                out.extend(clipped.into_iter().map(Polygon::into_storage));
            }
        }
        out
    }

    /// Set equality up to degenerate boundary artifacts: two equivalent
    /// decompositions with coincident edges can XOR to zero-AREA residue
    /// rings, which is_empty() would miscount as divergence.
    fn xor_shapes_empty(a: &Shapes, b: &Shapes) -> bool {
        xor_shapes_area(a, b) == 0
    }
}
