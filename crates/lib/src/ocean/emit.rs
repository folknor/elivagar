//! The ocean passes, run joined, each over its own shapefile source into
//! shared sort chunks, with emission counters.
//!
//! Reads through [`super::shapefile`], selects records by bounds and band,
//! quantizes on the pass grid and clips to the data bounds. The low-zoom pass
//! unions the pre-split pieces before descent. Parallel pyramid traversal
//! sends its records to the sort writer's spill coalescer.
//!
//! When the low-zoom union runs, it emits elapsed nanoseconds, input piece
//! and vertex counts, and output shape and vertex counts.

use super::band::{self, OceanBand, data_clip_rect, rect_contains};
use super::fills::{FillRange, FillSpans, compact_ranges, push_subtree_ranges};
#[cfg(test)]
use super::key::ShapefilePair;
#[cfg(test)]
use super::plan::OceanPass;
use super::plan::PassWindow;
use super::policy::{FULL_FILL_FEATURE_ID, ocean_params};
use super::shapefile::{Shapefile, ShapefileSource};
#[cfg(test)]
use crate::geometry::overlay::Contour;
use crate::geometry::poly::IntEmitScratch;
use crate::geometry::poly::boolean::{intersect_rect_into, normalize_pieces_into};
use crate::geometry::poly::frame::{
    Base,
    cell::RingCapError,
    grid::{Cell, Grid},
};
use crate::geometry::poly::polygon::{Draft, Normalized, Polygon, Rect, SourcePolygonView};
use crate::geometry::poly::pyramid::{
    HANDOFF_CELL_VERTICES, PyramidEmission, PyramidEmitKind, PyramidJob, PyramidParams,
    PyramidScratch, PyramidZooms, TileAddr, emit_shape_pyramid, prepare_shape_job, run_job,
};
use crate::geometry::polygon::Area;
use crate::geometry::projection::{MercBbox, Point};
use crate::geometry::tile_geom::GeomView;
use crate::pipeline::PipelineError;
use crate::shortbread::Layer;
use crate::sort::{self, FeatureOrder, SortWriter};
use crate::telemetry::{PyramidProducer, record_pyramid_stats};
use crate::wire_format::{append_feature, encode_attrs_bytes};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// Ocean input stats
// ---------------------------------------------------------------------------
//
// Shapefile processing runs the low-zoom pass (simplified when configured,
// full-resolution otherwise) and the full-resolution z8+ pass. Its input-side
// counts accumulate into these process-global atomics and are drained at
// OCEAN_END by emit_ocean_counters.
// OceanAcc records its output at each spill flush because the phase12 sort
// snapshot predates the ocean pass. The output counters use
// payload bytes only, matching the other sort_layer_*_bytes counters; its
// accumulator byte budget also includes PayloadRef storage and is not a
// comparable measure. The input side records how many shapefile shapes were
// read, how many overlapped the data bounds, how many polygon pieces they
// parsed into, and how many shapefile bytes were mapped. See
// reference/performance.md for ocean timings and memory measurements by workload.

struct OceanStats {
    shapes: AtomicU64,
    shapes_hit: AtomicU64,
    pieces: AtomicU64,
    shapefile_bytes: AtomicU64,
    records: AtomicU64,
    payload_bytes: AtomicU64,
    /// Full-fill tiles kept as spans, one per copy, and the span count.
    fill_tiles: AtomicU64,
    fill_spans: AtomicU64,
    zoom_records: [AtomicU64; ZOOM_COUNT],
    zoom_payload_bytes: [AtomicU64; ZOOM_COUNT],
}

static OCEAN_STATS: OceanStats = OceanStats {
    shapes: AtomicU64::new(0),
    shapes_hit: AtomicU64::new(0),
    pieces: AtomicU64::new(0),
    shapefile_bytes: AtomicU64::new(0),
    records: AtomicU64::new(0),
    payload_bytes: AtomicU64::new(0),
    fill_tiles: AtomicU64::new(0),
    fill_spans: AtomicU64::new(0),
    zoom_records: [const { AtomicU64::new(0) }; ZOOM_COUNT],
    zoom_payload_bytes: [const { AtomicU64::new(0) }; ZOOM_COUNT],
};

use crate::tiling::ZOOM_COUNT;

fn ocean_layer_stats_enabled() -> bool {
    crate::telemetry::layer_stats_enabled()
}

/// Discard ocean totals left by a previous failed sequential pipeline run.
pub(crate) fn reset_ocean_counters() {
    for counter in [
        &OCEAN_STATS.shapes,
        &OCEAN_STATS.shapes_hit,
        &OCEAN_STATS.pieces,
        &OCEAN_STATS.shapefile_bytes,
        &OCEAN_STATS.records,
        &OCEAN_STATS.payload_bytes,
        &OCEAN_STATS.fill_tiles,
        &OCEAN_STATS.fill_spans,
    ]
    .into_iter()
    .chain(OCEAN_STATS.zoom_records.iter())
    .chain(OCEAN_STATS.zoom_payload_bytes.iter())
    {
        counter.store(0, Ordering::Relaxed);
    }
}

/// At `OCEAN_END`, drain the `ocean_*` shapefile counts (shapes read, shapes
/// selected by the bounds and band filter, pre-union pieces, and mapped
/// bytes). For emitted records, report the ocean layer's record and
/// payload-byte totals. For the optional per-zoom breakdown, see
/// `ELIVAGAR_LAYER_STATS` in `reference/cli.md`.
pub(crate) fn emit_ocean_counters() {
    use crate::telemetry::emit_counter_u64;
    let shapes = OCEAN_STATS.shapes.swap(0, Ordering::Relaxed);
    let shapes_hit = OCEAN_STATS.shapes_hit.swap(0, Ordering::Relaxed);
    let pieces = OCEAN_STATS.pieces.swap(0, Ordering::Relaxed);
    let shapefile_bytes = OCEAN_STATS.shapefile_bytes.swap(0, Ordering::Relaxed);
    let records = OCEAN_STATS.records.swap(0, Ordering::Relaxed);
    let payload_bytes = OCEAN_STATS.payload_bytes.swap(0, Ordering::Relaxed);
    let fill_tiles = OCEAN_STATS.fill_tiles.swap(0, Ordering::Relaxed);
    let fill_spans = OCEAN_STATS.fill_spans.swap(0, Ordering::Relaxed);
    let zoom_records: [u64; ZOOM_COUNT] =
        std::array::from_fn(|z| OCEAN_STATS.zoom_records[z].swap(0, Ordering::Relaxed));
    let zoom_payload_bytes: [u64; ZOOM_COUNT] =
        std::array::from_fn(|z| OCEAN_STATS.zoom_payload_bytes[z].swap(0, Ordering::Relaxed));
    if shapes == 0 {
        return;
    }
    emit_counter_u64("ocean_shapes", shapes);
    emit_counter_u64("ocean_shapes_hit", shapes_hit);
    emit_counter_u64("ocean_pieces", pieces);
    emit_counter_u64("ocean_shapefile_bytes", shapefile_bytes);
    if fill_spans > 0 {
        emit_counter_u64("ocean_fill_tiles", fill_tiles);
        emit_counter_u64("ocean_fill_spans", fill_spans);
    }

    if records == 0 {
        return;
    }
    emit_counter_u64("sort_layer_ocean_records", records);
    emit_counter_u64("sort_layer_ocean_bytes", payload_bytes);
    if !ocean_layer_stats_enabled() {
        return;
    }
    for (z, (&records, &bytes)) in zoom_records.iter().zip(&zoom_payload_bytes).enumerate() {
        if records > 0 {
            emit_counter_u64(&format!("sort_layer_ocean_z{z}_records"), records);
        }
        if bytes > 0 {
            emit_counter_u64(&format!("sort_layer_ocean_z{z}_bytes"), bytes);
        }
    }
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

const LARGE_PIECE_VERTICES: usize = 1024;

pub(crate) enum OceanSource<const G: u8> {
    Draft(Polygon<Base<G>, Draft>),
    Normalized(Polygon<Base<G>, Normalized>),
}

impl<const G: u8> OceanSource<G> {
    fn vertex_count(&self) -> usize {
        match self {
            Self::Draft(p) => p.vertex_count(),
            Self::Normalized(p) => p.vertex_count(),
        }
    }

    #[cfg(test)]
    fn into_storage(self) -> Vec<Contour> {
        match self {
            Self::Draft(p) => p.into_storage(),
            Self::Normalized(p) => p.into_storage(),
        }
    }
}

impl<const G: u8> OceanSource<G> {
    fn view(&self) -> SourcePolygonView<'_, Base<G>> {
        match self {
            Self::Draft(p) => p.source_view(),
            Self::Normalized(p) => p.source_view(),
        }
    }
}

/// Union pre-split source pieces into seam-free shapes: every contour of
/// every piece goes into one soup, and the overlay engine's nonzero Simplify
/// re-derives ring roles geometrically. Quantization gives adjacent cells
/// bit-identical shared-edge coordinates, so interior cell edges cancel
/// exactly.
///
/// Each piece must contribute zero or positive winding everywhere. A positive
/// outer with negative holes inside it and disjoint hole interiors satisfies
/// this invariant. Piece interiors may overlap: the summed winding is positive
/// exactly where at least one piece contributes positive winding.
///
/// The soup is a contour stream, not a polygon: each piece's rings reach the
/// overlay in their stored order and winding. Building it through a polygon
/// builder would orient every piece after the first as a hole, and NonZero
/// Simplify would subtract it.
///
/// The overlay runs serially on the calling thread, while the high pass,
/// joined with this one, keeps the rest of the pool busy. Parallelizing the splitter inside it was refused on measurement; the
/// reasoning and reopen condition sit on `SplitSolver::process`.
///
/// A specialized mosaic assembler (stitch shared source-cell borders instead
/// of a general overlay, or reuse a dissolved topology across runs) was
/// refused on the same measurement: the whole union is 56 ms of a 2.7 s
/// artifact-active denmark run and 0.83 s of a 74 s world ocean-build
/// (2026-12-02), and a different contour decomposition at equal coverage
/// changes emitted bytes. `SplitSolver::split_segments` already merges
/// coincident opposite segments, so the seams cost little here.
fn union_pieces<const G: u8>(pieces: Vec<OceanSource<G>>) -> Vec<OceanSource<G>> {
    if pieces.len() <= 1 {
        return pieces;
    }
    let mut scratch = IntEmitScratch::new();
    let mut merged = Vec::new();
    let views: Vec<_> = pieces.iter().map(OceanSource::view).collect();
    normalize_pieces_into(&mut scratch, &views, Area::ZERO, &mut merged);
    merged.into_iter().map(OceanSource::Normalized).collect()
}
// Cap each parallel fold accumulator's in-flight payload well below the
// global sort_budget: with (piece x zoom) fan-out across many rayon workers,
// letting each balloon to the full budget before flushing would multiply peak
// RSS by the worker count. A flush is a memcpy into the shared spill
// coalescer (which owns chunk sizing), so small thresholds are cheap - the
// old direct-to-disk flushes at this size were the main source of the NA
// chunk fragmentation (2754 chunks, fan-in 1076; see sort::SpillCoalescer).
const OCEAN_CHUNK_SIZE_LIMIT: usize = 4 * 1024 * 1024;

struct ParsedOceanRecord<const G: u8> {
    pieces: Vec<OceanSource<G>>,
    shapes_hit: u64,
}

/// One reusable scratch per Rayon worker of the pool running a pass, owned
/// by the pass and dropped when its job tree drains, so nothing a pass
/// pooled outlives it. Within the pass, jobs cut on one scratch are
/// recycled on another; the contour pool's admission bounds are what keep
/// that inflow from accumulating on a worker.
struct WorkerScratches<const G: u8> {
    slots: Vec<Mutex<WorkerSlot<G>>>,
}

enum WorkerSlot<const G: u8> {
    Empty,
    Parked(Box<PyramidScratch<G>>),
    CheckedOut,
}

impl<const G: u8> WorkerScratches<G> {
    fn new() -> Self {
        Self {
            slots: (0..rayon::current_num_threads())
                .map(|_| Mutex::new(WorkerSlot::Empty))
                .collect(),
        }
    }

    fn slot(&self) -> Option<&Mutex<WorkerSlot<G>>> {
        rayon::current_thread_index().and_then(|index| self.slots.get(index))
    }

    /// Runs `f` on this worker's scratch. The slot lock is held only to move
    /// the scratch, never while `f` runs. `f` must not wait on the thread
    /// pool; if a job ever ran nested on a worker whose scratch is checked
    /// out, it would run on a fresh scratch dropped after it.
    fn with<R>(&self, f: impl FnOnce(&mut PyramidScratch<G>) -> R) -> R {
        let Some(slot) = self.slot() else {
            return f(&mut PyramidScratch::new());
        };
        let taken = {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match std::mem::replace(&mut *guard, WorkerSlot::CheckedOut) {
                WorkerSlot::Parked(scratch) => Some(scratch),
                WorkerSlot::Empty => Some(Box::new(PyramidScratch::new())),
                WorkerSlot::CheckedOut => {
                    *guard = WorkerSlot::CheckedOut;
                    None
                }
            }
        };
        let Some(mut scratch) = taken else {
            return f(&mut PyramidScratch::new());
        };
        let result = f(&mut scratch);
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = WorkerSlot::Parked(scratch);
        result
    }

    /// Bytes pooled by the parked scratches: the sum and the largest.
    fn pooled_bytes(&mut self) -> (usize, usize) {
        let mut sum = 0;
        let mut max = 0;
        for slot in &mut self.slots {
            let slot = slot
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let WorkerSlot::Parked(scratch) = slot {
                let bytes = scratch.pooled_bytes();
                sum += bytes;
                max = max.max(bytes);
            }
        }
        (sum, max)
    }
}

/// What every job of one pass shares.
struct OceanJobCtx<'a, const G: u8> {
    scratches: WorkerScratches<G>,
    pieces: &'a [OceanSource<G>],
    params: &'a PyramidParams<'a, G>,
    attrs_bytes: &'a [u8],
    first_emitted: u8,
    spill: &'a sort::SpillCoalescer<FeatureOrder>,
    chunk_size: usize,
    /// Records flushed by finished jobs. Meaningful only once the spill
    /// has finished without error.
    count: AtomicU64,
    /// Full-fill ranges of finished jobs, swept into spans after the pass.
    fills: Mutex<Vec<FillRange>>,
    /// Set by the first failing job; later jobs return without work.
    failed: AtomicBool,
    error: Mutex<Option<RingCapError>>,
}

impl<const G: u8> OceanJobCtx<'_, G> {
    fn fail(&self, err: RingCapError) {
        self.failed.store(true, Ordering::Relaxed);
        let mut slot = self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(err);
        }
    }
}

struct OceanAcc {
    records: Vec<sort::PayloadRef>,
    payload: Vec<u8>,
    count: u64,
    /// Full-fill subtree ranges, handed to the pass when the job finishes.
    fills: Vec<FillRange>,
}

impl OceanAcc {
    fn new() -> Self {
        Self {
            records: Vec::new(),
            payload: Vec::new(),
            count: 0,
            fills: Vec::new(),
        }
    }

    /// Moves this job's fill ranges into the pass, compacted first: one
    /// piece's subtrees are mostly Hilbert neighbours.
    fn hand_over_fills(&mut self, pass: &Mutex<Vec<FillRange>>) {
        if self.fills.is_empty() {
            return;
        }
        compact_ranges(&mut self.fills);
        pass.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append(&mut self.fills);
    }

    fn flush(&mut self, spill: &sort::SpillCoalescer<FeatureOrder>) {
        if self.records.is_empty() {
            return;
        }
        spill.append(&self.records, &self.payload);
        OCEAN_STATS
            .records
            .fetch_add(self.records.len() as u64, Ordering::Relaxed);
        OCEAN_STATS
            .payload_bytes
            .fetch_add(self.payload.len() as u64, Ordering::Relaxed);
        if ocean_layer_stats_enabled() {
            for record in &self.records {
                // Keys are minted for profile zooms only (SortKey::new).
                let zoom = usize::from(record.key.tile().zoom());
                OCEAN_STATS.zoom_records[zoom].fetch_add(1, Ordering::Relaxed);
                OCEAN_STATS.zoom_payload_bytes[zoom]
                    .fetch_add(record.len as u64, Ordering::Relaxed);
            }
        }
        self.count += self.records.len() as u64;
        self.records.clear();
        self.payload.clear();
    }

    fn flush_if_full(&mut self, spill: &sort::SpillCoalescer<FeatureOrder>, threshold: usize) {
        let bytes =
            self.payload.len() + self.records.len() * std::mem::size_of::<sort::PayloadRef>();
        if bytes >= threshold {
            self.flush(spill);
            // Avoid retaining the capacity needed for a single oversized record.
            if self.payload.capacity() > threshold.saturating_mul(4) {
                self.payload.shrink_to(threshold);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Features emitted (full fills included, one per copy) and the full-fill
/// spans that stand in for fill records.
type PassOutput = (u64, FillSpans);

/// Capture synthetic test inputs and run one pass over them. The window
/// must lie inside one pass.
#[cfg(test)]
#[allow(clippy::too_many_lines, clippy::unwrap_in_result)]
#[hotpath::measure]
pub(crate) fn process_ocean_shapefile(
    path: &std::path::Path,
    data_bounds: &MercBbox,
    min_zoom: u8,
    max_zoom: u8,
    sort_writer: &mut SortWriter<FeatureOrder>,
    band: Option<&OceanBand>,
) -> Result<u64, PipelineError> {
    process_ocean_shapefile_fills(path, data_bounds, min_zoom, max_zoom, sort_writer, band)
        .map(|(count, _)| count)
}

/// [`process_ocean_shapefile`], also returning the pass's full-fill spans.
#[cfg(test)]
pub(crate) fn process_ocean_shapefile_fills(
    path: &std::path::Path,
    data_bounds: &MercBbox,
    min_zoom: u8,
    max_zoom: u8,
    sort_writer: &mut SortWriter<FeatureOrder>,
    band: Option<&OceanBand>,
) -> Result<(u64, FillSpans), PipelineError> {
    let window = crate::tiling::ZoomRange::new(min_zoom, max_zoom)
        .and_then(|zooms| OceanPass::for_zoom(min_zoom).emission(zooms))
        .filter(|window| window.zooms().last() == max_zoom)
        .expect("test window lies inside one ocean pass");
    let source = ShapefileSource::capture(&ShapefilePair::from_shp(path))
        .map_err(|e| PipelineError::io("ocean shapefile is unreadable", e))?;
    process_ocean_pass(&source, data_bounds, window, sort_writer, band, 1)
}

/// [`process_ocean_passes`] over a single pass.
#[cfg(test)]
pub(crate) fn process_ocean_pass(
    source: &ShapefileSource,
    data_bounds: &MercBbox,
    window: PassWindow,
    sort_writer: &mut SortWriter<FeatureOrder>,
    band: Option<&OceanBand>,
    spill_lanes: usize,
) -> Result<PassOutput, PipelineError> {
    let mut outputs = process_ocean_passes(
        &[OceanPassInput { source, window }],
        data_bounds,
        sort_writer,
        band,
        spill_lanes,
    )?;
    Ok(outputs.remove(0))
}

/// One ocean pass to run: the source it parses and the zooms it emits.
#[derive(Clone, Copy)]
pub(crate) struct OceanPassInput<'a> {
    pub source: &'a ShapefileSource,
    pub window: PassWindow,
}

/// Runs the ocean passes concurrently and returns their outputs in the
/// order given.
///
/// The passes are independent: their geometry, pieces, scratches, feature
/// ids and fills are their own, and their zooms are disjoint, so their sort
/// keys never tie. Run one after the other, the low pass's serial union and
/// its few giant pieces held the machine near one core for seconds of the
/// world build while the high pass waited; joined, the high pass's parse and
/// job tree fill the pool around them. Each pass keeps its indexed parse
/// collection and ordered flattening, since piece order assigns feature ids.
///
/// Both passes flush into one spill coalescer, so the phase holds one spill
/// budget, not one per pass. Which records share a chunk then depends on the
/// schedule, as it already did between jobs of one pass; the merge orders
/// them, so no output byte depends on it. The chunks are adopted only once
/// every pass and the residual write have succeeded. A failure is reported
/// in pass order, then the spill's own write error.
///
/// `spill_lanes` is the run's thread count, as for every lane-sized spill.
#[hotpath::measure]
pub(crate) fn process_ocean_passes(
    passes: &[OceanPassInput<'_>],
    data_bounds: &MercBbox,
    sort_writer: &mut SortWriter<FeatureOrder>,
    band: Option<&OceanBand>,
    spill_lanes: usize,
) -> Result<Vec<PassOutput>, PipelineError> {
    // Ocean chunks share the current partitioned filename grammar and chunk
    // ID sequence with PBF chunks, so resume scans find the complete set.
    let spill = sort::SpillCoalescer::<FeatureOrder>::new(
        sort_writer.chunk_sink(),
        sort_writer.chunk_size_bytes(),
    )
    .with_write_lanes(spill_lanes);
    let chunk_size = sort_writer.chunk_size_bytes().min(OCEAN_CHUNK_SIZE_LIMIT);
    let outputs = run_joined(passes, &|input| {
        process_ocean_pass_into(input, data_bounds, band, &spill, chunk_size)
    })
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;

    // Every producer above has completed, so the verdict is final.
    //
    // The residual write here is the last thing the ocean phase does. On the
    // world build at the bounded-pool tree it wrote about 1 GB on helper lanes
    // in about 0.2 s of a 13.3 s phase, kernel-copy bound, with no near-idle
    // stretch before OCEAN_END. A multi-second near-idle end once seen on a
    // pre-lane, pre-job-tree build was several budget spills on a device
    // averaging ~29 ms write wait, not this residual. Timing only this call
    // would miss such a tail: if one recurs, time the budget spills and this
    // residual together. Overlapping it with SORT gains nothing, since SORT
    // needs the finished chunk files.
    let paths = spill
        .finish()
        .map_err(|err| PipelineError::io("ocean sort chunk write failed", err))?;
    sort_writer.adopt_chunk_files(paths);
    Ok(outputs)
}

/// Runs `f` over every input at once on the Rayon pool, results in input
/// order.
fn run_joined<T: Sync, R: Send>(inputs: &[T], f: &(dyn Fn(&T) -> R + Sync)) -> Vec<R> {
    match inputs {
        [] => Vec::new(),
        [only] => vec![f(only)],
        [first, rest @ ..] => {
            let (first, mut rest) = rayon::join(|| f(first), || run_joined(rest, f));
            rest.insert(0, first);
            rest
        }
    }
}

/// Run one ocean pass over one captured source, flushing into `spill`.
///
/// The source was scanned once when the run took its key, and the pass
/// parses only bytes verified against that scan (see `shapefile.rs`), so
/// nothing here re-hashes the file and no other bytes can reach the chunks
/// stamped with that key.
///
/// Construction is canonical: pieces are quantized on the pass grid, roots
/// are chosen at the pass's first zoom and descent follows the pass, so the
/// window's zooms only decide which constructed zooms are written. Descent
/// stops at the window's last zoom, which cannot change a shallower zoom, and
/// the sink drops zooms shallower than its first. `band`,
/// when an artifact serves the run, prunes the cells the artifact owns.
///
/// Each pass reads its own selected records, even when both passes were
/// handed one source (`z0-z14:<f>`, or the split pair naming one file):
/// capture is shared then, parsing is not. A fused reader that decodes a
/// shared record once for both grids was weighed and refused on payoff.
/// The production pair uses distinct files, so nothing is read twice there,
/// and on world ocean-build (bygg, 32 threads, 2026-12-02, cell 1e6903ba,
/// temporary timers) the full-file pass's whole parse stage took 110 ms
/// elapsed of a 13.3 s build. Verified reads, framing, projection, ring
/// grouping and hole validation summed about 2 s of per-record elapsed time,
/// excluding quantization and clipping. Revisit only if that work is
/// material in a representative shared-source build.
///
/// A fused reader must keep both selection bits through the decode and fan
/// each polygon out only to the passes that selected the record. It applies
/// the zero-area outer exception on each selecting grid separately, keeps
/// each pass's record and piece order (they assign feature ids and the
/// low-zoom union order), and reports failures low before high. Both grids
/// quantize from the original normalized f64 coordinates, never z7 from z14
/// coordinates: that double-rounds. At 0.499 of a z7 grid unit, direct
/// rounding gives 0, while z14 rounding gives 64 and then 1 at z7.
#[hotpath::measure]
fn process_ocean_pass_into(
    input: &OceanPassInput<'_>,
    data_bounds: &MercBbox,
    band: Option<&OceanBand>,
    spill: &sort::SpillCoalescer<FeatureOrder>,
    chunk_size: usize,
) -> Result<PassOutput, PipelineError> {
    let OceanPassInput { source, window } = *input;
    if band.is_some_and(OceanBand::is_empty) {
        eprintln!("  Ocean band is empty; skipping shapefile geometry");
        return Ok((0, FillSpans::default()));
    }
    eprintln!("  Reading {}", source.files().shp().display());

    let shapefile = Shapefile::index(source)?;
    eprintln!("  Source {:.1} MB", source.len() as f64 / (1024.0 * 1024.0));
    OCEAN_STATS.shapefile_bytes.fetch_add(
        u64::try_from(source.len()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );

    window.pass().with_grid(
        &shapefile,
        |grid, shapefile| {
            process_pass(
                grid,
                shapefile,
                data_bounds,
                window,
                band,
                band.map(|band| band.low),
                spill,
                chunk_size,
            )
        },
        |grid, shapefile| {
            process_pass(
                grid,
                shapefile,
                data_bounds,
                window,
                band,
                band.map(|band| band.high),
                spill,
                chunk_size,
            )
        },
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn process_pass<const G: u8>(
    grid: Grid<G>,
    shapefile: &Shapefile<'_>,
    data_bounds: &MercBbox,
    window: PassWindow,
    band: Option<&OceanBand>,
    pass_grid: Option<band::PassGrid<G>>,
    spill: &sort::SpillCoalescer<FeatureOrder>,
    chunk_size: usize,
) -> Result<PassOutput, PipelineError> {
    let pass = window.pass();
    let shape_count = shapefile.records().len();
    let data_rect = data_clip_rect(grid, data_bounds);

    // --- Parse phase: extract and clip polygons in parallel ---
    use rayon::prelude::*;

    let parsed_records: Result<Vec<ParsedOceanRecord<G>>, super::ShapefileError> = shapefile
        .records()
        .par_iter()
        .map_init(
            || (IntEmitScratch::new(), Vec::new()),
            |(scratch, read_scratch), &record| {
                // A record's pieces are local until it reads cleanly: on error
                // the whole collection fails and nothing escapes.
                let mut pieces = Vec::new();
                let hit = shapefile.read_polygons(
                    record,
                    read_scratch,
                    |merc_min, merc_max| record_wanted(merc_min, merc_max, data_bounds, band, pass),
                    |outer| grid.ocean_outer_collapses(outer),
                    |outer, inners| {
                        push_quantized_pieces(scratch, &mut pieces, outer, inners, grid, data_rect);
                    },
                )?;
                Ok(ParsedOceanRecord {
                    pieces,
                    shapes_hit: u64::from(hit),
                })
            },
        )
        .collect();
    let parsed_records = parsed_records?;
    let shapes_hit: u64 = parsed_records.iter().map(|record| record.shapes_hit).sum();
    let parsed_pieces: usize = parsed_records
        .iter()
        .map(|record| record.pieces.len())
        .sum();

    let mut pieces: Vec<OceanSource<G>> = Vec::with_capacity(parsed_pieces);
    for record in parsed_records {
        pieces.extend(record.pieces);
    }

    OCEAN_STATS.shapes.fetch_add(
        u64::try_from(shape_count).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    OCEAN_STATS
        .shapes_hit
        .fetch_add(shapes_hit, Ordering::Relaxed);
    // `ocean_pieces` keeps its documented meaning: parsed input pieces,
    // counted before the low-zoom union below.
    OCEAN_STATS.pieces.fetch_add(
        u64::try_from(pieces.len()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );

    // The source shapefiles arrive pre-split into grid cells, and each cell
    // used to descend the pyramid independently: adjacent cells simplified
    // their shared coastline into disagreeing shapes (seam wedges) and the
    // per-zoom min-area drop applied per cell fragment, deleting the smaller
    // half of any landform straddling a cell edge (half-peninsula spikes).
    // For the low-zoom pass the split grid is comparable to the tile size,
    // which made both artifacts obvious at z2, so its pieces are unioned into
    // seam-free shapes before descent. The z8-z14 full-polygons pass keeps
    // per-piece descent: its fixed pixel tolerances keep any seam mismatch
    // sub-pixel, and a world-scale union of the full polygons would dominate
    // `ocean-build`. Union input order is deterministic (rayon's indexed
    // collect preserves record order) and the overlay step is serial, so
    // emitted bytes stay deterministic.
    if pass.unions() {
        let union_start = std::time::Instant::now();
        let input_pieces = pieces.len();
        let input_vertices: usize = pieces.iter().map(OceanSource::vertex_count).sum();
        pieces = union_pieces(pieces);
        let output_vertices: usize = pieces.iter().map(OceanSource::vertex_count).sum();
        let union_elapsed = union_start.elapsed();
        eprintln!(
            "  Union: {input_pieces} pieces ({input_vertices} vertices) -> {} shapes ({output_vertices} vertices) in {union_elapsed:.2?}",
            pieces.len()
        );
        use crate::telemetry::{BusyCounter, emit_counter_u64};
        BusyCounter::OCEAN_UNION.emit(u64::try_from(union_elapsed.as_nanos()).unwrap_or(u64::MAX));
        emit_counter_u64(
            "ocean_union_input_pieces",
            u64::try_from(input_pieces).unwrap_or(u64::MAX),
        );
        emit_counter_u64(
            "ocean_union_input_vertices",
            u64::try_from(input_vertices).unwrap_or(u64::MAX),
        );
        emit_counter_u64(
            "ocean_union_shapes",
            u64::try_from(pieces.len()).unwrap_or(u64::MAX),
        );
        emit_counter_u64(
            "ocean_union_output_vertices",
            u64::try_from(output_vertices).unwrap_or(u64::MAX),
        );
    }

    let poly_count = pieces.len();
    eprintln!(
        "  {pass:?} pass: {shape_count} shapes, {shapes_hit} in bounds, {poly_count} polygons - processing in parallel"
    );

    // Flush each producer's records to the shared coalescer during traversal.
    // Collecting all ocean sort records would hold 10-30 GB at planet scale.
    let mut empty_attrs_bytes = Vec::new();
    encode_attrs_bytes(&mut empty_attrs_bytes, &[], G);

    // The traversal filter is band ownership only. The emission window must
    // not join it: a pruned cell loses its whole subtree, so filtering zooms
    // above the window here would drop every requested zoom below it.
    let tile_filter = |cell| pass_grid.is_none_or(|pass| pass.owns(cell));
    let tile_filter_dyn: Option<&(dyn Fn(Cell<G>) -> bool + Sync)> =
        band.map(|_| &tile_filter as &(dyn Fn(Cell<G>) -> bool + Sync));
    let zooms = PyramidZooms::new(grid, pass.first_zoom(), window.zooms().last())
        .expect("a pass window lies inside its pass grid");
    let params = ocean_params(grid, zooms, tile_filter_dyn);
    let first_emitted = window.zooms().first();
    let mut ctx = OceanJobCtx {
        scratches: WorkerScratches::new(),
        pieces: &pieces,
        params: &params,
        attrs_bytes: &empty_attrs_bytes,
        first_emitted,
        spill,
        chunk_size,
        count: AtomicU64::new(0),
        fills: Mutex::new(Vec::new()),
        failed: AtomicBool::new(false),
        error: Mutex::new(None),
    };
    // One job tree per pass. Every piece starts as a job; a large piece's
    // job places it on its root range, and from there range halves and large
    // child cells are spawned as they are cut, so the pyramid of one big
    // coastline piece spreads across the pool instead of running on the
    // worker that drew it. The scope drains every job, including those left
    // after a failure, before the pass reads the verdict; records already
    // spilled then belong to a run that is returning an error.
    rayon::scope(|scope| {
        let ctx = &ctx;
        for piece_idx in 0..pieces.len() {
            scope.spawn(move |scope| ocean_piece_job(scope, ctx, piece_idx));
        }
    });
    emit_parked_pool_bytes(&mut ctx.scratches, pass.first_zoom());
    let OceanJobCtx {
        scratches,
        count,
        error,
        fills,
        ..
    } = ctx;
    drop(scratches);
    if let Some(err) = error
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(err.into());
    }

    // Records this pass flushed; the caller finishes the shared spill.
    let records = count.into_inner();
    let fills = FillSpans::from_ranges(
        fills
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let fill_tiles = fills.fill_tiles();
    OCEAN_STATS
        .fill_tiles
        .fetch_add(fill_tiles, Ordering::Relaxed);
    OCEAN_STATS
        .fill_spans
        .fetch_add(fills.len() as u64, Ordering::Relaxed);
    // Features count every fill copy, as when each was a sort record.
    let count = records + fill_tiles;

    eprintln!(
        "  {pass:?} pass: {poly_count} polygons, {count} features ({fill_tiles} full fills in {} spans)",
        fills.len()
    );
    Ok((count, fills))
}

fn push_quantized_pieces<const G: u8>(
    scratch: &mut IntEmitScratch,
    pieces: &mut Vec<OceanSource<G>>,
    outer: &[Point],
    inners: &[Vec<Point>],
    grid: Grid<G>,
    data_rect: Rect<Base<G>>,
) {
    // Quantization is cheap (about 15 ms CPU per denmark run); the clip
    // below is not, and it depends on the extract. Why neither moves into
    // the artifact is on `band::pass_owns_root_range`.
    let Some(shape) = grid.quantize_ocean(outer, inners) else {
        return;
    };

    // The common case for an in-bounds extract: the shape lies entirely
    // inside the data bounds - the boolean is an expensive identity.
    if rect_contains(data_rect, shape.bbox()) {
        pieces.push(OceanSource::Draft(shape));
        return;
    }

    // A protruding polygon goes through the general overlay, and stays there.
    // Measured on artifact-active denmark locations (bygg, 32 threads,
    // 2026-12-02, temporary per-clip timers): the high pass clips 21
    // polygons for about 713 ms of summed CPU, but four of 0.37 to 0.57M
    // vertices take 128 to 150 ms each in parallel, so the slowest single
    // overlay is about 150 ms of a 167 ms parse stage. The low pass clips
    // sum about 11 ms. The passes run joined, so the low pass's union and
    // job tree overlap that tail without touching geometry or piece ids.
    //
    // Other routes were weighed and refused. The descent's fast rect clip
    // (`clip_rect.rs`) takes a normalized fragment, and its snap certificate
    // does not repair the self-intersections this overlay resolves under
    // nonzero fill in a freshly quantized shape; it also rounds corner
    // crossings differently. No cheap byte-exact bypass was found: edges
    // inside the rect still node against each other, and the flattened
    // piece order assigns feature ids, so equal coverage is not equal
    // bytes. Any route change here is an output change for extracts, and for
    // the world artifact too: the reader accepts sources in [-1, 2], which
    // the world rect clips, so changing those bytes bumps
    // OCEAN_POLICY_VERSION.
    let mut clipped = Vec::new();
    intersect_rect_into(scratch, &shape, data_rect, Area::ZERO, &mut clipped);
    pieces.extend(clipped.into_iter().map(OceanSource::Normalized));
}

/// Does this pass want a record with these projected bounds? It must overlap
/// the data bounds, and when an artifact serves the run, reach a root range
/// the computed side owns on this pass.
fn record_wanted(
    merc_min: Point,
    merc_max: Point,
    data_bounds: &MercBbox,
    band: Option<&OceanBand>,
    pass: super::plan::OceanPass,
) -> bool {
    if merc_max.x < data_bounds.min_x
        || merc_min.x > data_bounds.max_x
        || merc_max.y < data_bounds.min_y
        || merc_min.y > data_bounds.max_y
    {
        return false;
    }
    band.is_none_or(|band| band::pass_owns_root_range(merc_min, merc_max, band, pass))
}

/// The record sink for one piece. Zooms shallower than `first_emitted`, the
/// window's first zoom, are constructed but not written. A full subtree
/// becomes fill ranges (`super::fills`), never sort records; a full fill
/// arriving as a tile is written as a record like any fragment.
///
/// Fragments stay sort records by measurement: with fills out of the sort,
/// world `ocean-build` spends about 4.4 s of 18 s in sort and assembly, and
/// a producer owned by output partition would repeat a piece's descent for
/// every partition it reaches (reference/performance.md, "Ocean full fills
/// are spans, not sort records").
fn ocean_sink<'a>(
    feature_id: u64,
    attrs_bytes: &'a [u8],
    first_emitted: u8,
    acc: &'a mut OceanAcc,
    mut after_record: impl FnMut(&mut OceanAcc) + 'a,
) -> impl FnMut(TileAddr, GeomView<'_>, PyramidEmitKind) + 'a {
    move |cell: TileAddr, geom: GeomView<'_>, kind: PyramidEmitKind| {
        if let PyramidEmitKind::FullSubtree { bottom } = kind {
            if bottom >= first_emitted {
                push_subtree_ranges(
                    &mut acc.fills,
                    cell.z,
                    cell.tx,
                    cell.ty,
                    first_emitted,
                    bottom,
                );
            }
            return;
        }
        if cell.z < first_emitted {
            return;
        }
        let tile_id = crate::tiling::TileId::at(cell.z, cell.tx, cell.ty);
        let key = sort::SortKey::new(tile_id, Layer::Ocean, 0);
        let range = append_feature(
            &mut acc.payload,
            if kind == PyramidEmitKind::FullFill {
                FULL_FILL_FEATURE_ID
            } else {
                feature_id
            },
            geom,
            attrs_bytes,
        );
        acc.records.push(sort::PayloadRef {
            key,
            offset: range.start,
            len: range.len(),
        });
        after_record(acc);
    }
}

/// Reports what the workers' parked pools hold once a pass has drained:
/// the sum over workers and the largest single worker, by capacity.
fn emit_parked_pool_bytes<const G: u8>(scratches: &mut WorkerScratches<G>, first_zoom: u8) {
    let (sum, max) = scratches.pooled_bytes();
    crate::telemetry::emit_counter_usize(&format!("ocean_parked_pool_bytes_z{first_zoom}"), sum);
    crate::telemetry::emit_counter_usize(
        &format!("ocean_parked_pool_bytes_max_z{first_zoom}"),
        max,
    );
}

/// Folds a finished job's verdict into the pass. A successful job flushes
/// its remaining records; a failed one signals cancellation first and drops
/// them, since the pass is returning an error.
fn finish_ocean_job<const G: u8, T>(
    ctx: &OceanJobCtx<'_, G>,
    mut acc: OceanAcc,
    emission: PyramidEmission<T>,
) -> Option<T> {
    record_pyramid_stats(PyramidProducer::Ocean, emission.stats);
    match emission.result {
        Ok(value) => {
            acc.flush(ctx.spill);
            acc.hand_over_fills(&ctx.fills);
            ctx.count.fetch_add(acc.count, Ordering::Relaxed);
            Some(value)
        }
        Err(err) => {
            ctx.fail(err);
            None
        }
    }
}

/// The first job of one piece. A small piece runs its whole pyramid on the
/// parked scratch. A large piece is normalized and placed on its root range
/// on a scratch of its own, dropped with the job, so the pool that held the
/// whole piece does not outlive it on a worker; the root range then runs as
/// a job of its own.
#[hotpath::measure]
fn ocean_piece_job<'s, const G: u8>(
    scope: &rayon::Scope<'s>,
    ctx: &'s OceanJobCtx<'s, G>,
    piece_idx: usize,
) {
    if ctx.failed.load(Ordering::Relaxed) {
        return;
    }
    let piece = &ctx.pieces[piece_idx];
    let mut acc = OceanAcc::new();
    if piece.vertex_count() < LARGE_PIECE_VERTICES {
        let emission = ctx.scratches.with(|scratch| {
            let mut sink = ctx.sink(piece_idx, &mut acc);
            emit_shape_pyramid(&piece.view(), ctx.params, scratch, &mut sink)
        });
        finish_ocean_job(ctx, acc, emission);
        return;
    }
    let mut scratch = PyramidScratch::new();
    let emission = prepare_shape_job(&piece.view(), ctx.params, &mut scratch);
    drop(scratch);
    if let Some(Some(job)) = finish_ocean_job(ctx, acc, emission) {
        scope.spawn(move |scope| ocean_range_job(scope, ctx, piece_idx, job));
    }
}

/// One subtree of a large piece. Range halves, large child cells and the
/// pending cuts of a large batch come back as new jobs and are spawned once
/// this one has finished, released its scratch and flushed. The scratch is
/// chosen by the job's input: range jobs, cells over the handoff size and
/// pending cuts (whose input is the parent batch) run on a scratch of their
/// own, dropped with the job; cells within it run on the worker's pass
/// scratch. That keeps
/// whole pieces and root ranges off the worker scratches. The contours and
/// shells those scratches pool are bounded by the contour pool's admission
/// limits; their empty batch pools are not, and stay small.
#[hotpath::measure]
fn ocean_range_job<'s, const G: u8>(
    scope: &rayon::Scope<'s>,
    ctx: &'s OceanJobCtx<'s, G>,
    piece_idx: usize,
    job: PyramidJob<G>,
) {
    if ctx.failed.load(Ordering::Relaxed) {
        return;
    }
    let mut acc = OceanAcc::new();
    let mut handoff = Vec::new();
    let own_scratch = job.is_range() || job.vertex_count() > HANDOFF_CELL_VERTICES;
    let run = |scratch: &mut PyramidScratch<G>| {
        let mut sink = ctx.sink(piece_idx, &mut acc);
        run_job(
            job,
            ctx.params,
            scratch,
            &mut sink,
            &mut handoff,
            HANDOFF_CELL_VERTICES,
        )
    };
    let emission = if own_scratch {
        run(&mut PyramidScratch::new())
    } else {
        ctx.scratches.with(run)
    };
    finish_ocean_job(ctx, acc, emission);
    for job in handoff {
        scope.spawn(move |scope| ocean_range_job(scope, ctx, piece_idx, job));
    }
}

impl<'a, const G: u8> OceanJobCtx<'a, G> {
    fn sink<'b>(
        &'b self,
        piece_idx: usize,
        acc: &'b mut OceanAcc,
    ) -> impl FnMut(TileAddr, GeomView<'_>, PyramidEmitKind) + 'b {
        ocean_sink(
            piece_idx as u64,
            self.attrs_bytes,
            self.first_emitted,
            acc,
            |acc: &mut OceanAcc| acc.flush_if_full(self.spill, self.chunk_size),
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::geometry::poly::RawPolygonFixture as Shape;

    fn union_pieces<const G: u8>(pieces: Vec<Shape>) -> Vec<Shape> {
        super::union_pieces(
            pieces
                .into_iter()
                .map(draft_source(Grid::<G>::new()))
                .collect(),
        )
        .into_iter()
        .map(OceanSource::into_storage)
        .collect()
    }

    fn draft_source<const G: u8>(grid: Grid<G>) -> impl Fn(Shape) -> OceanSource<G> {
        move |shape| OceanSource::Draft(fixture(grid.space(), shape).expect("valid ocean fixture"))
    }

    use super::super::shapefile::test_files::*;
    use super::*;
    use crate::geometry::poly::IntPoint;
    use crate::geometry::poly::test_support::fixture;
    use std::fs;
    use std::path::Path;

    fn quantize_polygon<const G: u8>(outer: &[Point], inners: &[Vec<Point>]) -> Shape {
        Grid::<G>::new()
            .quantize_ocean(outer, inners)
            .expect("valid ocean fixture")
            .into_storage()
    }

    const Z0_CELL: TileAddr = TileAddr { z: 0, tx: 0, ty: 0 };

    fn record_osm_id(data: &[u8]) -> u64 {
        // The sort record payload leads with the raw little-endian osm_id
        // (wire_format.rs layout), not a protobuf message.
        u64::from_le_bytes(data[0..8].try_into().expect("record osm_id"))
    }

    /// Records as a sorted multiset of (key, payload bytes): jobs emit in
    /// schedule order, the sort orders them.
    fn record_set(payload: &[u8], records: &[sort::PayloadRef]) -> Vec<(sort::SortKey, Vec<u8>)> {
        let mut set: Vec<_> = records
            .iter()
            .map(|r| (r.key, payload[r.offset..r.offset + r.len].to_vec()))
            .collect();
        set.sort();
        set
    }

    #[test]
    fn ocean_worker_reuses_scratch_across_whole_pieces_and_jobs() {
        // The square fits inside z1/0/0 and is 300 units wide at z0,
        // above the ocean minimum area at both zooms.
        let pieces = [draft_source(Grid::<1>::new())(vec![vec![
            IntPoint::new(600, 600),
            IntPoint::new(1200, 600),
            IntPoint::new(1200, 1200),
            IntPoint::new(600, 1200),
        ]])];
        let params = ocean_params(
            Grid::new(),
            PyramidZooms::new(Grid::<1>::new(), 0, 1).expect("test zooms"),
            None,
        );
        let mut attrs = Vec::new();
        encode_attrs_bytes(&mut attrs, &[], 1);
        // One worker, so every job below reuses the same parked scratch.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("test pool");
        pool.install(|| {
            let scratches = WorkerScratches::<1>::new();
            let whole = || {
                let mut acc = OceanAcc::new();
                scratches.with(|scratch| {
                    // The no-op spill callback leaves emitted records buffered.
                    let mut sink = ocean_sink(77, &attrs, 0, &mut acc, |_| {});
                    emit_shape_pyramid(&pieces[0].view(), &params, scratch, &mut sink)
                        .result
                        .expect("whole piece emits");
                });
                assert!(!acc.records.is_empty(), "ocean piece must emit records");
                record_set(&acc.payload, &acc.records)
            };
            let jobs = || {
                let mut acc = OceanAcc::new();
                let mut queue: Vec<_> =
                    prepare_shape_job(&pieces[0].view(), &params, &mut PyramidScratch::new())
                        .result
                        .expect("preparation succeeds")
                        .into_iter()
                        .collect();
                let mut ran = 0;
                while let Some(job) = queue.pop() {
                    ran += 1;
                    scratches.with(|scratch| {
                        let mut sink = ocean_sink(77, &attrs, 0, &mut acc, |_| {});
                        run_job(
                            job,
                            &params,
                            scratch,
                            &mut sink,
                            &mut queue,
                            HANDOFF_CELL_VERTICES,
                        )
                        .result
                        .expect("job emits");
                    });
                }
                assert_eq!(ran, 1, "a small piece is one root job");
                record_set(&acc.payload, &acc.records)
            };
            let first = whole();
            assert!(
                matches!(
                    *scratches.slots[0].lock().expect("slot"),
                    WorkerSlot::Parked(_)
                ),
                "the worker parks its scratch after a job"
            );
            assert_eq!(jobs(), first);
            assert_eq!(whole(), first);
            assert_eq!(jobs(), first);
        });
    }

    fn sink_fixture() -> crate::geometry::tile_geom::TileGeomBuf {
        let mut geom = crate::geometry::tile_geom::TileGeomBuf::default();
        assert!(geom.push_ring(
            crate::geometry::poly::polygon::RingRole::Outer,
            &[(0, 0), (1, 0), (1, 1), (0, 0)]
        ));
        geom
    }

    #[test]
    fn ocean_sink_spills_before_the_traversal_returns() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "ocean_sink_spills_before_the_traversal_returns",
        );
        let writer =
            SortWriter::<FeatureOrder>::new(dir.as_path(), 1, sort::ChunkCompression::None)
                .expect("sort writer");
        let spill = sort::SpillCoalescer::<FeatureOrder>::new(writer.chunk_sink(), 1);
        let mut acc = OceanAcc::new();
        let mut attrs = Vec::new();
        encode_attrs_bytes(&mut attrs, &[], 1);
        let cell = TileAddr { z: 1, tx: 0, ty: 0 };
        let geometry = sink_fixture();
        {
            let mut sink = ocean_sink(77, &attrs, 1, &mut acc, |acc| acc.flush_if_full(&spill, 1));
            sink(Z0_CELL, geometry.view(), PyramidEmitKind::Fragment);
            assert_eq!(writer.chunk_count(), 0, "skip zooms outside the window");
            sink(cell, geometry.view(), PyramidEmitKind::Fragment);
            assert_eq!(writer.chunk_count(), 1);
            sink(cell, geometry.view(), PyramidEmitKind::FullFill);
            assert_eq!(writer.chunk_count(), 2);
        }
        assert!(acc.records.is_empty());
        assert!(acc.payload.is_empty());
        assert_eq!(acc.count, 2);
        assert_eq!(spill.finish().expect("spill paths").len(), 2);
    }

    #[test]
    fn overlapping_piece_zero_fragment_and_full_fill_have_distinct_ids() {
        let cell = TileAddr {
            z: 8,
            tx: 100,
            ty: 100,
        };
        let grid = Grid::<8>::new();
        let rect = grid.buffered_rect(grid.cell(cell.z, cell.tx, cell.ty).expect("fixture cell"));
        let rectangle = |rect: Rect<Base<8>>| {
            vec![vec![
                IntPoint::new(rect.min_x(), rect.min_y()),
                IntPoint::new(rect.max_x(), rect.min_y()),
                IntPoint::new(rect.max_x(), rect.max_y()),
                IntPoint::new(rect.min_x(), rect.max_y()),
            ]]
        };
        // Piece zero crosses the tile edge, while piece one overlaps it by
        // only a narrow strip and covers the complete buffered tile.
        let piece_zero = rectangle(Rect::new(
            grid.space(),
            rect.min_x() - 3_000,
            rect.min_y() + 1_000,
            rect.min_x() + 240,
            rect.min_y() + 1_040,
        ));
        let piece_one = rectangle(Rect::new(
            grid.space(),
            rect.min_x() - 2_048,
            rect.min_y() - 2_048,
            rect.max_x() + 2_048,
            rect.max_y() + 2_048,
        ));
        let params = ocean_params(grid, PyramidZooms::new(grid, 8, 8).unwrap(), None);
        let mut attrs = Vec::new();
        encode_attrs_bytes(&mut attrs, &[], 8);
        let tile_id = crate::tiling::TileId::at(cell.z, cell.tx, cell.ty);

        let mut fragment_acc = OceanAcc::new();
        let mut fragment_kinds = Vec::new();
        let mut fragment_sink = ocean_sink(0, &attrs, 0, &mut fragment_acc, |_| {});
        let mut scratch = PyramidScratch::new();
        emit_shape_pyramid(
            &draft_source(grid)(piece_zero).view(),
            &params,
            &mut scratch,
            &mut |at: TileAddr, geom, kind| {
                if at == cell {
                    fragment_kinds.push(kind);
                }
                fragment_sink(at, geom, kind);
            },
        )
        .result
        .expect("ocean fragment emits");
        drop(fragment_sink);

        let mut fill_acc = OceanAcc::new();
        let mut fill_kinds = Vec::new();
        let mut fill_sink = ocean_sink(1, &attrs, 0, &mut fill_acc, |_| {});
        let mut scratch = PyramidScratch::new();
        emit_shape_pyramid(
            &draft_source(grid)(piece_one).view(),
            &params,
            &mut scratch,
            &mut |at: TileAddr, geom, kind| {
                if at == cell {
                    fill_kinds.push(kind);
                }
                fill_sink(at, geom, kind);
            },
        )
        .result
        .expect("ocean fill emits");
        drop(fill_sink);

        assert!(fragment_kinds.contains(&PyramidEmitKind::Fragment));
        assert!(fill_kinds.contains(&PyramidEmitKind::FullSubtree { bottom: 8 }));
        let id_for_tile = |acc: &OceanAcc| {
            acc.records.iter().find_map(|r| {
                (r.key.tile() == tile_id).then(|| record_osm_id(r.bytes(&acc.payload)))
            })
        };
        assert_eq!(id_for_tile(&fragment_acc), Some(0));
        // The fill is a span, not a record; assembly gives it the canonical
        // fill record, whose id differs from piece zero's.
        assert_eq!(id_for_tile(&fill_acc), None);
        let spans = FillSpans::from_ranges(fill_acc.fills.clone());
        assert_eq!(
            spans
                .clipped(tile_id.raw(), tile_id.raw() + 1)
                .next()
                .map(|s| s.copies),
            Some(1)
        );
        assert_eq!(
            record_osm_id(&super::super::fills::full_fill_record()),
            FULL_FILL_FEATURE_ID
        );
    }

    /// Assembly stands `full_fill_record` in for every tile of a fill span,
    /// so it must be byte for byte the record the sink writes for a full
    /// tile.
    #[test]
    fn the_canonical_fill_record_is_the_sink_s_full_tile_record() {
        let mut acc = OceanAcc::new();
        let mut attrs = Vec::new();
        encode_attrs_bytes(&mut attrs, &[], 14);
        crate::geometry::poly::pyramid::with_full_tile_geometry(|geom| {
            let mut sink = ocean_sink(5, &attrs, 0, &mut acc, |_| {});
            sink(Z0_CELL, geom, PyramidEmitKind::FullFill);
        });
        assert_eq!(
            acc.records[0].bytes(&acc.payload),
            super::super::fills::full_fill_record().as_slice()
        );
    }

    #[test]
    fn full_fill_uses_canonical_id_and_fragment_keeps_piece_id() {
        let mut acc = OceanAcc::new();
        let attrs = [0];
        let geometry = sink_fixture();
        let mut sink = ocean_sink(77, &attrs, 0, &mut acc, |_| {});
        sink(Z0_CELL, geometry.view(), PyramidEmitKind::FullFill);
        sink(Z0_CELL, geometry.view(), PyramidEmitKind::Fragment);
        drop(sink);
        let first = acc.records[0];
        assert_eq!(
            record_osm_id(first.bytes(&acc.payload)),
            FULL_FILL_FEATURE_ID
        );
        assert_eq!(record_osm_id(acc.records[1].bytes(&acc.payload)), 77);
        let mut sink = ocean_sink(88, &attrs, 0, &mut acc, |_| {});
        sink(Z0_CELL, geometry.view(), PyramidEmitKind::FullFill);
        drop(sink);
        assert_eq!(
            first.bytes(&acc.payload),
            acc.records[2].bytes(&acc.payload),
            "full fills from different pieces retain identical payloads"
        );
    }

    #[test]
    fn piece_zero_fragment_round_trips_as_explicit_some_zero_id() {
        let mut acc = OceanAcc::new();
        // The decode side expects the encoded attrs-table form, exactly as
        // process_ocean_shapefile builds it - a bare empty Vec parses as a
        // truncated record and add_feature_to_layer rejects it.
        let mut attrs = Vec::new();
        encode_attrs_bytes(&mut attrs, &[], 14);
        let geometry = sink_fixture();
        let mut sink = ocean_sink(0, &attrs, 0, &mut acc, |_| {});
        sink(Z0_CELL, geometry.view(), PyramidEmitKind::Fragment);
        drop(sink);
        let data = acc.records[0].bytes(&acc.payload);
        let mut layer = crate::mvt::FixtureLayer::new("ocean");
        crate::wire_format::add_feature_to_layer(&mut layer, data).unwrap();
        assert_eq!(layer.features()[0].id, Some(0));

        let encoded = crate::mvt::encode_tile(&[&layer]);
        // Feature id 0 is present as the explicit varint field form, not
        // elided as a protobuf default.
        assert!(encoded.windows(2).any(|bytes| bytes == [8, 0]));
    }

    fn merc_square(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Vec<Point> {
        vec![
            Point { x: min_x, y: min_y },
            Point { x: max_x, y: min_y },
            Point { x: max_x, y: max_y },
            Point { x: min_x, y: max_y },
        ]
    }

    #[test]
    fn union_soup_keeps_piece_outer_winding() {
        use crate::geometry::poly::ring::signed_area_2x;
        let pieces = [
            quantize_polygon::<7>(&merc_square(0.25, 0.25, 0.5, 0.5), &[]),
            quantize_polygon::<7>(&merc_square(0.5, 0.25, 0.75, 0.5), &[]),
        ];
        let mut scratch = IntEmitScratch::new();
        let mut merged = Vec::new();
        let sources = pieces.clone().map(draft_source(Grid::<7>::new()));
        let views = sources.each_ref().map(OceanSource::view);
        normalize_pieces_into(&mut scratch, &views, Area::ZERO, &mut merged);
        assert_eq!(merged.len(), 1);
        // The guard: the union's outer must keep the pieces' positive
        // winding, so a reversed outer out of the soup path fails here.
        assert!(merged[0].holes().is_empty());
        assert!(signed_area_2x(merged[0].outer()).get() > 0);
        assert_eq!(
            union_pieces::<7>(Vec::from(pieces)),
            merged
                .into_iter()
                .map(Polygon::into_storage)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn union_pieces_merges_adjacent_cells_and_cancels_shared_edge() {
        use crate::geometry::poly::ring::signed_area_2x;
        // Two cells sharing the x=0.5 edge, as the pre-split source data
        // delivers them. Quantization puts the shared edge on bit-identical
        // coordinates, so the union must merge them into one seam-free shape
        // whose area is exactly the sum.
        let a = quantize_polygon::<7>(&merc_square(0.25, 0.25, 0.5, 0.5), &[]);
        let b = quantize_polygon::<7>(&merc_square(0.5, 0.25, 0.75, 0.5), &[]);
        let sum =
            signed_area_2x(&a[0]).get().unsigned_abs() + signed_area_2x(&b[0]).get().unsigned_abs();
        let merged = union_pieces::<7>(vec![a, b]);
        assert_eq!(merged.len(), 1, "adjacent cells must merge into one shape");
        assert_eq!(merged[0].len(), 1, "no holes expected");
        assert_eq!(signed_area_2x(&merged[0][0]).get().unsigned_abs(), sum);
    }

    #[test]
    fn union_of_split_pieces_restores_unsplit_pyramid_emission() {
        // The half-peninsula defect, end to end through pyramid emission. A
        // bump straddles the split edge x=0.5, sized so each half is ~200
        // z0-px^2 (under ocean_min_area's 256) while the whole is ~400 (over):
        // per-piece descent drops both halves at z0, the unioned pieces must
        // emit exactly what the unsplit shape emits at every zoom.
        const MAXZ: u8 = 2;
        let grid = Grid::<MAXZ>::new();
        let w = 20.0 / 4096.0; // 20 z0 pixels in merc units
        let half = w / 2.0;
        let p = |x: f64, y: f64| Point { x, y };
        let s_unsplit = quantize_polygon::<MAXZ>(
            &[
                p(0.25, 0.25),
                p(0.5 - half, 0.25),
                p(0.5 - half, 0.25 - w),
                p(0.5 + half, 0.25 - w),
                p(0.5 + half, 0.25),
                p(0.75, 0.25),
                p(0.75, 0.5),
                p(0.25, 0.5),
            ],
            &[],
        );
        let piece_a = quantize_polygon::<MAXZ>(
            &[
                p(0.25, 0.25),
                p(0.5 - half, 0.25),
                p(0.5 - half, 0.25 - w),
                p(0.5, 0.25 - w),
                p(0.5, 0.5),
                p(0.25, 0.5),
            ],
            &[],
        );
        let piece_b = quantize_polygon::<MAXZ>(
            &[
                p(0.5, 0.25 - w),
                p(0.5 + half, 0.25 - w),
                p(0.5 + half, 0.25),
                p(0.75, 0.25),
                p(0.75, 0.5),
                p(0.5, 0.5),
            ],
            &[],
        );

        type Emitted = Vec<(u8, u32, u32, Vec<u32>)>;
        let emit_shapes = |shapes: &[Shape]| -> Emitted {
            let params = ocean_params(grid, PyramidZooms::new(grid, 0, MAXZ).unwrap(), None);
            let mut out: Emitted = Vec::new();
            let mut sink = |cell: TileAddr, geom: GeomView<'_>, _kind: PyramidEmitKind| {
                out.push((cell.z, cell.tx, cell.ty, crate::mvt::view_words(geom)));
            };
            let mut scratch = PyramidScratch::new();
            for shape in shapes {
                emit_shape_pyramid(
                    &draft_source(grid)(shape.clone()).view(),
                    &params,
                    &mut scratch,
                    &mut sink,
                )
                .result
                .expect("ocean shape emits");
            }
            out
        };

        let reference = emit_shapes(&[s_unsplit]);
        let per_piece = emit_shapes(&[piece_a.clone(), piece_b.clone()]);
        let unioned = emit_shapes(&union_pieces::<MAXZ>(vec![piece_a, piece_b]));

        // Calibration, both directions: per-piece emission must actually
        // exhibit the defect at z0 (bump halves dropped), or this test proves
        // nothing about the fix.
        let z0 = |emitted: &Emitted| -> Vec<Vec<u32>> {
            emitted
                .iter()
                .filter(|(z, _, _, _)| *z == 0)
                .map(|(_, _, _, geom)| geom.clone())
                .collect()
        };
        assert_ne!(
            z0(&reference),
            z0(&per_piece),
            "per-piece z0 emission must differ from unsplit (the defect)"
        );
        assert_eq!(
            reference, unioned,
            "unioned pieces must emit exactly the unsplit shape's pyramid"
        );
    }

    #[test]
    fn union_pieces_partial_shared_edge_with_extra_segmentation() {
        use crate::geometry::poly::ring::signed_area_2x;
        // B shares only part of A's right edge and carries an extra collinear
        // vertex on the shared segment - the split source's real shape: cell
        // edges meet with differing vertex segmentation and partial extent.
        let a = quantize_polygon::<2>(&merc_square(0.25, 0.25, 0.5, 0.5), &[]);
        let b = quantize_polygon::<2>(
            &[
                Point { x: 0.5, y: 0.3 },
                Point { x: 0.75, y: 0.3 },
                Point { x: 0.75, y: 0.45 },
                Point { x: 0.5, y: 0.45 },
                Point { x: 0.5, y: 0.375 },
            ],
            &[],
        );
        let sum =
            signed_area_2x(&a[0]).get().unsigned_abs() + signed_area_2x(&b[0]).get().unsigned_abs();
        let merged = union_pieces::<2>(vec![a, b]);
        assert_eq!(merged.len(), 1, "partial-edge neighbours must merge");
        assert_eq!(merged[0].len(), 1);
        assert_eq!(signed_area_2x(&merged[0][0]).get().unsigned_abs(), sum);
    }

    #[test]
    fn union_pieces_reassembles_island_split_across_cells() {
        // An island straddling the cell edge arrives as boundary notches in
        // both cells' outer rings (a clipped hole touching the clip edge is a
        // notch, not a hole). The union must close it back into a real hole.
        let a = quantize_polygon::<2>(
            &[
                Point { x: 0.25, y: 0.25 },
                Point { x: 0.5, y: 0.25 },
                Point { x: 0.5, y: 0.35 },
                Point { x: 0.45, y: 0.35 },
                Point { x: 0.45, y: 0.4 },
                Point { x: 0.5, y: 0.4 },
                Point { x: 0.5, y: 0.5 },
                Point { x: 0.25, y: 0.5 },
            ],
            &[],
        );
        let b = quantize_polygon::<2>(
            &[
                Point { x: 0.5, y: 0.25 },
                Point { x: 0.75, y: 0.25 },
                Point { x: 0.75, y: 0.5 },
                Point { x: 0.5, y: 0.5 },
                Point { x: 0.5, y: 0.4 },
                Point { x: 0.55, y: 0.4 },
                Point { x: 0.55, y: 0.35 },
                Point { x: 0.5, y: 0.35 },
            ],
            &[],
        );
        let merged = union_pieces::<2>(vec![a, b]);
        assert_eq!(merged.len(), 1, "the two cells must merge into one shape");
        assert_eq!(
            merged[0].len(),
            2,
            "the split island must come back as a hole"
        );
    }

    #[test]
    fn union_pieces_keeps_holes_and_disjoint_pieces() {
        let holed = quantize_polygon::<7>(
            &merc_square(0.1, 0.1, 0.4, 0.4),
            &[merc_square(0.2, 0.2, 0.3, 0.3)],
        );
        assert_eq!(holed.len(), 2);
        let solo = quantize_polygon::<7>(&merc_square(0.6, 0.6, 0.7, 0.7), &[]);
        let merged = union_pieces::<7>(vec![holed, solo]);
        assert_eq!(merged.len(), 2, "disjoint pieces must stay separate");
        let mut ring_counts: Vec<usize> = merged.iter().map(Vec::len).collect();
        ring_counts.sort_unstable();
        assert_eq!(ring_counts, vec![1, 2], "the hole must survive the union");
    }

    #[test]
    fn union_pieces_fills_a_hole_with_an_overlapping_piece() {
        use crate::geometry::poly::ring::signed_area_2x;

        let holed = quantize_polygon::<7>(
            &merc_square(0.125, 0.125, 0.625, 0.625),
            &[merc_square(0.25, 0.25, 0.5, 0.5)],
        );
        assert_eq!(holed.len(), 2);
        let cover = quantize_polygon::<7>(&merc_square(0.1875, 0.1875, 0.5625, 0.5625), &[]);
        let expected_area = signed_area_2x(&holed[0]).get().unsigned_abs();
        let merged = union_pieces::<7>(vec![holed, cover]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].len(), 1, "the overlapping piece fills the hole");
        assert_eq!(
            signed_area_2x(&merged[0][0]).get().unsigned_abs(),
            expected_area
        );
    }

    #[test]
    fn process_ocean_shapefile_emits_features_when_bbox_overlaps() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "process_ocean_shapefile_emits_features_when_bbox_overlaps",
        );
        let shp_path = dir.as_path().join("ocean_test.shp");
        write_test_polygon_shapefile(&shp_path);

        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(dir.as_path(), 1 << 20, sort::ChunkCompression::None)
                .unwrap();
        let bounds = MercBbox {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 1.0,
            max_y: 1.0,
        };

        let emitted =
            process_ocean_shapefile(&shp_path, &bounds, 0, 0, &mut sort_writer, None).unwrap();

        assert!(emitted > 0, "expected ocean features to be emitted");

        let mut reader = sort_writer.finish().unwrap();
        let mut count = 0u64;
        for partition in reader.take_partitions() {
            let mut pr = sort::SortPartitionReader::<FeatureOrder>::open(&partition).unwrap();
            while pr.next().unwrap().is_some() {
                count += 1;
            }
        }
        assert_eq!(count, emitted, "emitted count should match sorted records");
    }

    #[test]
    fn ocean_artifact_bytes_are_independent_of_worker_count() {
        use crate::archive::Archive;
        use crate::tile_detail::{Strictness, decode_detail_tile};
        use crate::tiling::TileId;
        use std::num::NonZeroUsize;

        let dir = crate::SCRATCH.dir(
            module_path!(),
            "ocean_artifact_bytes_are_independent_of_worker_count",
        );
        let shp = dir.as_path().join("ocean.shp");
        let rectangle = |west, south, east, north| {
            vec![
                (west, south),
                (west, north),
                (east, north),
                (east, south),
                (west, south),
            ]
        };
        // Both pieces fit in one z12 tile. The larger one covers the buffered
        // z14 tile at local x=1, y=1. Both contribute fragments at x=2, y=1.
        write_single_record_polygon_shapefile(
            &shp,
            &[
                rectangle(2_000.0, -5_350.0, 5_350.0, -2_000.0),
                rectangle(5_550.0, -4_000.0, 6_500.0, -3_000.0),
            ],
        );
        let build = |workers| {
            let threads = NonZeroUsize::new(workers).expect("nonzero worker count");
            let output = dir.as_path().join(format!("ocean-{workers}.pmtiles"));
            let scratch = dir.as_path().join(format!("scratch-{workers}"));
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .expect("create ocean worker pool")
                .install(|| crate::ocean_build(&shp, None, &output, &scratch, 6, threads))
                .expect("build ocean artifact");
            output
        };
        let two = build(2);
        let four = build(4);
        let two_bytes = std::fs::read(&two).expect("read two-worker artifact");
        let four_bytes = std::fs::read(four).expect("read four-worker artifact");
        assert!(
            two_bytes == four_bytes,
            "ocean PMTiles bytes differ between two and four workers"
        );

        let archive = Archive::open(&two).expect("open ocean artifact");
        let runs = archive.read_all_runs().expect("read ocean runs");
        let feature_ids_at = |x: u32| {
            let blob = runs
                .find(TileId::at(14, 8_192 + x, 8_193))
                .expect("fixture tile exists");
            let bytes = archive.read_tile(blob).expect("read fixture tile");
            decode_detail_tile(&bytes, Strictness::Strict)
                .expect("decode fixture tile")
                .layers
                .into_iter()
                .flat_map(|layer| layer.features.into_iter().map(|feature| feature.id))
                .collect::<Vec<_>>()
        };
        assert_eq!(feature_ids_at(1), [Some(FULL_FILL_FEATURE_ID)]);
        let fragments = feature_ids_at(2);
        assert_eq!(fragments.len(), 2, "both pieces emit into the edge tile");
        assert!(
            fragments
                .iter()
                .all(|&id| id.is_some() && id != Some(FULL_FILL_FEATURE_ID))
        );
    }

    fn sorted_records(
        dir: &Path,
        run: impl FnOnce(&mut SortWriter<FeatureOrder>),
    ) -> Vec<(sort::SortKey, Box<[u8]>)> {
        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(dir, 1 << 20, sort::ChunkCompression::None).unwrap();
        run(&mut sort_writer);
        let mut reader = sort_writer.finish().unwrap();
        let mut records = Vec::new();
        for partition in reader.take_partitions() {
            let mut pr = sort::SortPartitionReader::<FeatureOrder>::open(&partition).unwrap();
            while let Some(record) = pr.next().unwrap() {
                records.push((record.key, record.data));
            }
        }
        records.sort();
        records
    }

    /// A narrowed window truncates ocean emission without moving
    /// construction: each pass still quantizes on its z7 or z14 grid and
    /// roots at its own first zoom, so a narrowed run's tiles are exactly a
    /// full build's tiles at those zooms.
    #[test]
    fn zoom_window_ocean_emission_equals_full_emission_restricted() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "zoom_window_ocean_emission_equals_full_emission_restricted",
        );
        let shp_path = dir.as_path().join("island.shp");
        // A ragged ring about a z10 tile across near the map centre, small
        // enough to keep z14 descent to a few hundred tiles.
        let mut ring: Vec<(f64, f64)> = (0..48)
            .map(|i| {
                let angle = f64::from(i) * std::f64::consts::TAU / 48.0;
                let radius = 20_000.0 + 6_000.0 * (f64::from(i) * 1.7).sin();
                (
                    radius * angle.cos() + 3_000.0,
                    radius * angle.sin() - 2_000.0,
                )
            })
            .collect();
        ring.push(ring[0]);
        write_single_record_polygon_shapefile(&shp_path, &[ring]);
        let bounds = MercBbox {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 1.0,
            max_y: 1.0,
        };
        let source = ShapefileSource::capture(&ShapefilePair::from_shp(&shp_path)).unwrap();
        // Records and full fills, each fill as (tile id, copies).
        let run_window = |dir: &Path, min_zoom: u8, max_zoom: u8| {
            let mut fills = FillSpans::default();
            let records = sorted_records(dir, |writer| {
                for pass in OceanPass::ALL {
                    let zooms =
                        crate::tiling::ZoomRange::new(min_zoom, max_zoom).expect("test window");
                    if let Some(window) = pass.emission(zooms) {
                        let (_, pass_fills) =
                            process_ocean_pass(&source, &bounds, window, writer, None, 1).unwrap();
                        fills = std::mem::take(&mut fills).merge(pass_fills);
                    }
                }
            });
            let fills: Vec<(u64, u32)> = fills
                .spans()
                .iter()
                .flat_map(|span| (span.start..span.end()).map(move |id| (id, span.copies)))
                .collect();
            (records, fills)
        };
        let in_window = |id: u64, min_zoom: u8, max_zoom: u8| {
            let zoom = crate::tiling::TileId::new(id).unwrap().zoom();
            min_zoom <= zoom && zoom <= max_zoom
        };
        let (full, full_fills) =
            run_window(&dir.as_path().join("full"), 0, crate::tiling::MAX_ZOOM);
        assert!(!full_fills.is_empty(), "the fixture has full tiles");
        for (min_zoom, max_zoom) in [(3, 5), (0, 9), (6, 12), (10, 14), (5, 5)] {
            let (narrowed, narrowed_fills) = run_window(
                &dir.as_path().join(format!("w{min_zoom}-{max_zoom}")),
                min_zoom,
                max_zoom,
            );
            let restricted: Vec<_> = full
                .iter()
                .filter(|(key, _)| in_window(key.tile().raw(), min_zoom, max_zoom))
                .cloned()
                .collect();
            let restricted_fills: Vec<_> = full_fills
                .iter()
                .filter(|(id, _)| in_window(*id, min_zoom, max_zoom))
                .copied()
                .collect();
            assert!(
                !narrowed.is_empty() || !narrowed_fills.is_empty(),
                "window z{min_zoom}-z{max_zoom} emits ocean"
            );
            assert_eq!(
                narrowed, restricted,
                "window z{min_zoom}-z{max_zoom} must equal the full build there"
            );
            assert_eq!(
                narrowed_fills, restricted_fills,
                "window z{min_zoom}-z{max_zoom} fills must equal the full build there"
            );
        }
    }

    #[test]
    fn process_ocean_shapefile_emits_nothing_when_bbox_disjoint() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "process_ocean_shapefile_emits_nothing_when_bbox_disjoint",
        );
        let shp_path = dir.as_path().join("ocean_test_disjoint.shp");
        write_test_polygon_shapefile(&shp_path);

        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(dir.as_path(), 1 << 20, sort::ChunkCompression::None)
                .unwrap();
        // Mercator data bounds outside [0,1] should not intersect any valid projected shape.
        let disjoint_bounds = MercBbox {
            min_x: 2.0,
            min_y: 2.0,
            max_x: 3.0,
            max_y: 3.0,
        };

        let emitted =
            process_ocean_shapefile(&shp_path, &disjoint_bounds, 0, 0, &mut sort_writer, None)
                .unwrap();

        assert_eq!(emitted, 0, "expected no ocean features for disjoint bounds");
    }

    #[test]
    fn process_ocean_shapefile_handles_polygon_with_hole() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "process_ocean_shapefile_handles_polygon_with_hole",
        );
        let shp_path = dir.as_path().join("ocean_test_hole.shp");
        write_test_polygon_with_hole_shapefile(&shp_path);

        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(dir.as_path(), 1 << 20, sort::ChunkCompression::None)
                .unwrap();
        let bounds = MercBbox {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 1.0,
            max_y: 1.0,
        };

        let emitted =
            process_ocean_shapefile(&shp_path, &bounds, 0, 0, &mut sort_writer, None).unwrap();
        assert!(emitted > 0, "expected ocean features to be emitted");

        let mut reader = sort_writer.finish().unwrap();
        let partition = reader
            .take_partitions()
            .into_iter()
            .next()
            .expect("expected at least one partition");
        let rec = sort::SortPartitionReader::<FeatureOrder>::open(&partition)
            .unwrap()
            .next()
            .unwrap()
            .expect("expected at least one record");
        let rings = crate::wire_format::FeatureRecord::read(&rec.data)
            .unwrap()
            .geom
            .parts()
            .count();
        assert_eq!(emitted, 1, "one z0 feature");
        assert_eq!(rings, 2, "the hole survives emission");
    }

    fn world() -> MercBbox {
        MercBbox {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 1.0,
            max_y: 1.0,
        }
    }

    #[test]
    fn an_empty_band_skips_without_reading_the_index() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "an_empty_band_skips_without_reading_the_index",
        );
        let shp_path = dir.as_path().join("empty_band.shp");
        write_test_polygon_shapefile(&shp_path);
        fs::write(shp_path.with_extension("shx"), [0_u8; 64]).unwrap();
        let source = ShapefileSource::capture(&ShapefilePair::from_shp(&shp_path)).unwrap();
        let band = OceanBand::for_bounds(&world());
        assert!(band.is_empty(), "world bounds leave no computed band");
        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(dir.as_path(), 1 << 20, sort::ChunkCompression::None)
                .unwrap();
        let window = OceanPass::Low
            .emission(crate::tiling::ZoomRange::new(0, 0).unwrap())
            .unwrap();
        let (emitted, _) =
            process_ocean_pass(&source, &world(), window, &mut sort_writer, Some(&band), 1)
                .unwrap();
        assert_eq!(emitted, 0);
    }

    #[test]
    fn a_changed_header_is_refused_before_it_is_parsed() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_changed_header_is_refused_before_it_is_parsed",
        );
        let shp_path = dir.as_path().join("changed.shp");
        write_test_polygon_shapefile(&shp_path);
        let source = ShapefileSource::capture(&ShapefilePair::from_shp(&shp_path)).unwrap();
        let mut shp = fs::read(&shp_path).unwrap();
        write_u32_le(&mut shp, 108, 3); // a malformed shape type
        fs::write(&shp_path, shp).unwrap();
        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(dir.as_path(), 1 << 20, sort::ChunkCompression::None)
                .unwrap();
        let window = OceanPass::Low
            .emission(crate::tiling::ZoomRange::new(0, 0).unwrap())
            .unwrap();
        let err = process_ocean_pass(&source, &world(), window, &mut sort_writer, None, 1)
            .expect_err("changed input");
        assert!(
            err.to_string()
                .contains("changed after the source key was taken"),
            "{err}"
        );
    }

    #[test]
    fn a_ring_error_after_a_delivered_polygon_leaves_no_records() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_ring_error_after_a_delivered_polygon_leaves_no_records",
        );
        let shp_path = dir.as_path().join("late_error.shp");
        let square = |x0: f64, y0: f64, x1: f64, y1: f64| {
            vec![(x0, y0), (x0, y1), (x1, y1), (x1, y0), (x0, y0)]
        };
        let mut unclosed = square(4.0e6, 0.0, 5.0e6, 1.0e6);
        unclosed[4] = (4.5e6, 0.5e6);
        // Reading the second outer delivers the first polygon; the third
        // ring then fails its closure check.
        write_single_record_polygon_shapefile(
            &shp_path,
            &[
                square(0.0, 0.0, 1.0e6, 1.0e6),
                square(2.0e6, 0.0, 3.0e6, 1.0e6),
                unclosed,
            ],
        );
        let chunks = dir.as_path().join("chunks");
        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(&chunks, 1 << 20, sort::ChunkCompression::None)
                .unwrap();
        let err = process_ocean_shapefile(&shp_path, &world(), 0, 0, &mut sort_writer, None)
            .expect_err("unclosed ring fails the pass");
        assert!(err.to_string().contains("not closed"));
        let mut reader = sort_writer.finish().unwrap();
        assert!(
            reader.take_partitions().is_empty(),
            "no provisional pieces escape a failed record"
        );
    }

    #[test]
    fn a_malformed_record_fails_the_pass() {
        let dir = crate::SCRATCH.dir(module_path!(), "a_malformed_record_fails_the_pass");
        let shp_path = dir.as_path().join("bad_part.shp");
        write_test_polygon_shapefile(&shp_path);
        let mut shp = fs::read(&shp_path).unwrap();
        write_u32_le(&mut shp, 100 + 8 + 44, 6);
        fs::write(&shp_path, shp).unwrap();
        let mut sort_writer =
            SortWriter::<FeatureOrder>::new(dir.as_path(), 1 << 20, sort::ChunkCompression::None)
                .unwrap();
        let err = process_ocean_shapefile(&shp_path, &world(), 0, 0, &mut sort_writer, None)
            .expect_err("out-of-range part index should fail");
        let cause = std::error::Error::source(&err)
            .and_then(|e| e.downcast_ref::<super::super::ShapefileError>())
            .expect("the shapefile refusal is retained as the cause");
        assert!(matches!(cause, super::super::ShapefileError::Malformed(_)));
        assert_eq!(err.kind(), crate::pipeline::ErrorKind::InputRefused);
        assert_eq!(err.kind().exit_code(), 65);
        assert!(
            err.to_string().starts_with("invalid shapefile record 1"),
            "{err}"
        );
    }

    /// Joined passes report a failure in pass order, whichever finishes
    /// first, and adopt no chunks from a failed phase.
    #[test]
    fn joined_passes_report_failures_in_pass_order() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "joined_passes_report_failures_in_pass_order",
        );
        let shapefile = |name: &str, corrupt: Option<(usize, u32)>, after_capture: bool| {
            let path = dir.as_path().join(name);
            write_test_polygon_shapefile(&path);
            let corrupt_now = |path: &std::path::Path| {
                if let Some((offset, value)) = corrupt {
                    let mut shp = fs::read(path).unwrap();
                    write_u32_le(&mut shp, offset, value);
                    fs::write(path, shp).unwrap();
                }
            };
            if !after_capture {
                corrupt_now(&path);
            }
            let source = ShapefileSource::capture(&ShapefilePair::from_shp(&path)).unwrap();
            if after_capture {
                corrupt_now(&path);
            }
            source
        };
        let good = shapefile("good.shp", None, false);
        // An out-of-range part index, and a shape type changed after the scan.
        let malformed = shapefile("malformed.shp", Some((100 + 8 + 44, 6)), false);
        let changed = shapefile("changed.shp", Some((108, 3)), true);
        let low = OceanPass::Low
            .emission(crate::tiling::ZoomRange::new(0, 0).unwrap())
            .unwrap();
        let high = OceanPass::High
            .emission(crate::tiling::ZoomRange::new(8, 8).unwrap())
            .unwrap();
        let run = |low_source: &ShapefileSource, high_source: &ShapefileSource| {
            let chunks = dir.as_path().join("chunks");
            drop(fs::remove_dir_all(&chunks));
            let mut sort_writer =
                SortWriter::<FeatureOrder>::new(&chunks, 1 << 20, sort::ChunkCompression::None)
                    .unwrap();
            let err = process_ocean_passes(
                &[
                    OceanPassInput {
                        source: low_source,
                        window: low,
                    },
                    OceanPassInput {
                        source: high_source,
                        window: high,
                    },
                ],
                &world(),
                &mut sort_writer,
                None,
                4,
            )
            .expect_err("a failed pass fails the phase")
            .to_string();
            let mut reader = sort_writer.finish().unwrap();
            assert!(
                reader.take_partitions().is_empty(),
                "a failed phase adopts no chunks"
            );
            err
        };
        let err = run(&good, &malformed);
        assert!(err.starts_with("invalid shapefile record 1"), "{err}");
        let err = run(&changed, &malformed);
        assert!(
            err.contains("changed after the source key was taken"),
            "{err}"
        );
    }
}
