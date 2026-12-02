use std::sync::atomic::{AtomicU64, Ordering};

use super::fifo::emit_counter_u64;

/// Whether `ELIVAGAR_LAYER_STATS` is set, read once per process: the one
/// reader both the pipeline and the ocean flush path consult.
///
/// The per-layer per-zoom sort stats (records, bytes, fanout percentiles,
/// threshold counts) are a ~800-counter firehose - roughly 26 layers x 15 zooms
/// x several metrics - that swamps `brokkr sidecar --counters` and floods an
/// optimizer's context. They are diagnostic detail wanted only during layer or
/// fanout-cap analysis, so they are emitted only when the variable is set. The
/// per-layer totals (`sort_layer_<name>_records`/`_bytes`) are always emitted.
///
/// The gate is about volume, not cost: the pipeline's are emitted at end of
/// run and never touch timing; the ocean flush path asks per flush, which is
/// why the answer is cached. brokkr's `capture_env` records the variable with
/// the run, so a run carrying the firehose is identifiable from its results row.
pub(crate) fn layer_stats_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ELIVAGAR_LAYER_STATS").is_some())
}

macro_rules! counter_name {
    (Wait, $stem:expr) => {
        concat!($stem, "_wait_ns")
    };
    (Busy, $stem:expr) => {
        concat!($stem, "_ns")
    };
    ($prefix:literal, $stem:expr) => {
        concat!($prefix, $stem)
    };
}

macro_rules! counter_group {
    ($struct_name:ident, $kind:tt { $($field:ident),+ $(,)? }) => {
        pub(crate) struct $struct_name {
            $(pub(crate) $field: AtomicU64,)*
        }
        impl $struct_name {
            const fn new() -> Self {
                Self { $($field: AtomicU64::new(0),)* }
            }
            fn reset(&self) {
                $(self.$field.store(0, Ordering::Relaxed);)*
            }
            fn drain(&self, mut emit: impl FnMut(&'static str, u64)) {
                $(
                    let value = self.$field.swap(0, Ordering::Relaxed);
                    if value > 0 {
                        emit(counter_name!($kind, stringify!($field)), value);
                    }
                )*
            }
        }
    };
}

counter_group!(
    WaitCounters,
    Wait {
        sort_chunk_write,
        sort_flush,
        sort_open,
        sort_finish,
        assemble_partition_batch,
        assemble_claim_window,
        pmtiles_write,
        pmtiles_leaf_send,
        way_block_send,
        way_budget,
        way_result_send,
        node_block_send,
        node_worker_join,
        prepass_join,
        input_hash_join,
        read_raw_send,
        read_decoded_send,
        read_decoded_recv,
    }
);

// Ring-cap partition accounting (geometry/poly/pyramid.rs). Emission runs on
// many workers and on three entry paths - the ocean extract pass, ocean-build,
// and OSM ways/relations - so the tallies live in one process-global pair of
// atomics rather than per-path locals. Observability only: the gate is
// ring-cap-census.mjs at zero over the cap, plus the internal-invariant error
// the partition returns if a shape stays over the cap in an indivisible rect.
counter_group!(RingCapCounters, "ring_cap_" {
    partitions,
    pieces,
});

// Rect-cut routes of the polygon pyramid (geometry/poly/clip_rect.rs), one
// count per shape visit, kept apart for the two producers so a computed-ocean
// run can tell its ocean cuts from its OSM ones. skip: bbox outside the rect;
// identity: bbox inside; fast: the half-plane clip handled it; refused_*: the
// exact boolean ran because the crossing walk could not pair (chain), the snap
// certificate refused a rounded pass (snap), or several outers kept a hole
// (split_holes). The fallback rate of real cuts is refused over fast plus
// refused. Ring-cap partitions and the ocean data-rect clip call the boolean
// directly and are not counted here.
counter_group!(RectClipOsmCounters, "rect_clip_osm_" {
    skip,
    identity,
    fast,
    refused_chain,
    refused_snap,
    refused_split_holes,
});

counter_group!(RectClipOceanCounters, "rect_clip_ocean_" {
    skip,
    identity,
    fast,
    refused_chain,
    refused_snap,
    refused_split_holes,
});

// Full-fill subtrees of the polygon pyramid (geometry/poly/pyramid.rs):
// `subtrees` counts owned cells whose fragment is exactly the buffered cell
// rect, `tiles` the owned full-tile sink calls their expansion made, roots
// included. A sink may still drop a call (the ocean sink skips zooms before
// a piece's first emitted zoom), so `tiles` bounds the records from above.
// Counted per producer so the OSM and ocean shares stay apart.
counter_group!(FullFillOsmCounters, "full_fill_osm_" {
    subtrees,
    tiles,
});

counter_group!(FullFillOceanCounters, "full_fill_ocean_" {
    subtrees,
    tiles,
});

macro_rules! add_rect_clip {
    ($group:expr, $tally:expr) => {{
        let t = $tally;
        for (counter, value) in [
            (&$group.skip, t.skip),
            (&$group.identity, t.identity),
            (&$group.fast, t.fast),
            (&$group.refused_chain, t.refused_chain),
            (&$group.refused_snap, t.refused_snap),
            (&$group.refused_split_holes, t.refused_split_holes),
        ] {
            if value > 0 {
                counter.fetch_add(value, Ordering::Relaxed);
            }
        }
    }};
}

/// Which producer ran a pyramid emission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PyramidProducer {
    Osm,
    Ocean,
}

/// Add one emission's pyramid stats to the run totals. Only nonzero fields
/// touch the shared atomics.
pub(crate) fn record_pyramid_stats(
    producer: PyramidProducer,
    stats: crate::geometry::poly::pyramid::PyramidStats,
) {
    if stats.ring_cap_partitions > 0 {
        RING_CAP
            .partitions
            .fetch_add(stats.ring_cap_partitions, Ordering::Relaxed);
    }
    if stats.ring_cap_pieces > 0 {
        RING_CAP
            .pieces
            .fetch_add(stats.ring_cap_pieces, Ordering::Relaxed);
    }
    let (subtrees, tiles) = match producer {
        PyramidProducer::Osm => {
            add_rect_clip!(RECT_CLIP_OSM, stats.rect_clip);
            (&FULL_FILL_OSM.subtrees, &FULL_FILL_OSM.tiles)
        }
        PyramidProducer::Ocean => {
            add_rect_clip!(RECT_CLIP_OCEAN, stats.rect_clip);
            (&FULL_FILL_OCEAN.subtrees, &FULL_FILL_OCEAN.tiles)
        }
    };
    if stats.full_fill_subtrees > 0 {
        subtrees.fetch_add(stats.full_fill_subtrees, Ordering::Relaxed);
    }
    if stats.full_fill_tiles > 0 {
        tiles.fetch_add(stats.full_fill_tiles, Ordering::Relaxed);
    }
}

// Relation assembly salvage and refusals (geometry/multipolygon/).
// `unclosed_chains` counts member edges still unrecovered after the
// mixed-role pass, `degenerate_rings` selected cycles with fewer than 3
// distinct positions, `short_members` member ways under 2 distinct
// coordinates, `duplicate_members` repeated identical member edges,
// `orphan_inners` inner regions with less than half their area inside the
// outers they overlap, promoted to shells (none when no outer exists).
// `winding_relations` and `unrepresentable_relations` are whole relations
// refused for a world-winding or world-wide lift, or a vertex outside the
// overlay interval.
counter_group!(MultipolygonCounters, "multipolygon_" {
    unclosed_chains,
    degenerate_rings,
    short_members,
    orphan_inners,
    duplicate_members,
    winding_relations,
    unrepresentable_relations,
});

// OSM polygon copies refused because a vertex quantizes outside the overlay
// engine's coordinate interval (emit.rs). One count per
// attempted world copy per layer match, not per source polygon: antimeridian
// unwrapping follows each previous vertex without bound, so a path winding
// round the globe many times can reach it. Before the refusal such a copy
// aborted the run or overflowed the engine's arithmetic.
counter_group!(OsmPolygonCounters, "osm_polygon_" {
    copy_unrepresentable,
});

// One refusal per attempted OSM line world copy per layer match.
counter_group!(OsmLineCounters, "osm_line_" {
    copy_unrepresentable,
});

// Layer matches dropped from closed ways that wind the world, one per
// dropped match (a way losing a fill and a label counts two). Such a way has
// no interior in the lifted plane, so every match that needs one - a polygon,
// a centroid or point-on-surface label, an area rule - is refused before
// area finalization; its line matches still emit.
counter_group!(OsmWayCounters, "osm_way_" {
    winding_interior_matches_refused,
});

// Phase12 work spans cover node-block processing, the way tasks'
// block-local pin pre-pass,
// drain-thread result handling, and relation processing. The way and relation
// totals sum work across Rayon threads. Read these alongside the wait counters
// to see how busy the pipeline's workers are.
counter_group!(
    BusyCounters,
    Busy {
        phase12_node_blocks,
        phase12_block_pins,
        phase12_drain,
        phase12_relation_tail,
    }
);

/// Process-global stall accumulators, drained by `emit_run_counters`.
pub(crate) static WAIT: WaitCounters = WaitCounters::new();

/// Process-global busy-time accumulators, drained with [`WAIT`].
pub(crate) static BUSY: BusyCounters = BusyCounters::new();

/// Process-global ring-cap partition tallies; drained with [`WAIT`].
/// `partitions` counts normalized shapes split at the consumer's ring limit.
/// `pieces` counts the resulting pieces.
pub(crate) static RING_CAP: RingCapCounters = RingCapCounters::new();

/// Process-global rect-cut route tallies of OSM polygons; drained with [`WAIT`].
pub(crate) static RECT_CLIP_OSM: RectClipOsmCounters = RectClipOsmCounters::new();

/// Process-global rect-cut route tallies of ocean polygons; drained with [`WAIT`].
pub(crate) static RECT_CLIP_OCEAN: RectClipOceanCounters = RectClipOceanCounters::new();

/// Process-global full-fill subtree tallies of OSM polygons; drained with [`WAIT`].
pub(crate) static FULL_FILL_OSM: FullFillOsmCounters = FullFillOsmCounters::new();

/// Process-global full-fill subtree tallies of ocean polygons; drained with [`WAIT`].
pub(crate) static FULL_FILL_OCEAN: FullFillOceanCounters = FullFillOceanCounters::new();

/// Process-global multipolygon salvage tallies; drained with [`WAIT`].
pub(crate) static MULTIPOLYGON: MultipolygonCounters = MultipolygonCounters::new();

/// Process-global OSM polygon refusal tallies; drained with [`WAIT`].
pub(crate) static OSM_POLYGON: OsmPolygonCounters = OsmPolygonCounters::new();

/// Process-global OSM line refusal tallies; drained with [`WAIT`].
pub(crate) static OSM_LINE: OsmLineCounters = OsmLineCounters::new();

/// Process-global OSM way interior refusal tallies; drained with [`WAIT`].
pub(crate) static OSM_WAY: OsmWayCounters = OsmWayCounters::new();

/// Discard totals left by a previous failed run before starting the next one.
/// Pipeline runs must be sequential because these accumulators are shared.
pub(crate) fn reset_run_counters() {
    WAIT.reset();
    BUSY.reset();
    RING_CAP.reset();
    RECT_CLIP_OSM.reset();
    RECT_CLIP_OCEAN.reset();
    FULL_FILL_OSM.reset();
    FULL_FILL_OCEAN.reset();
    MULTIPOLYGON.reset();
    OSM_POLYGON.reset();
    OSM_LINE.reset();
    OSM_WAY.reset();
    super::fifo::reset_fifo();
}

/// Drain accumulated stall, busy, ring-cap, rect-cut route, multipolygon and OSM copy refusal
/// totals to the sidecar. Call once at end of run; a no-op per counter when
/// nothing accumulated.
pub(crate) fn emit_run_counters() {
    WAIT.drain(emit_counter_u64);
    BUSY.drain(emit_counter_u64);
    RING_CAP.drain(emit_counter_u64);
    RECT_CLIP_OSM.drain(emit_counter_u64);
    RECT_CLIP_OCEAN.drain(emit_counter_u64);
    FULL_FILL_OSM.drain(emit_counter_u64);
    FULL_FILL_OCEAN.drain(emit_counter_u64);
    MULTIPOLYGON.drain(emit_counter_u64);
    OSM_POLYGON.drain(emit_counter_u64);
    OSM_LINE.drain(emit_counter_u64);
    OSM_WAY.drain(emit_counter_u64);
}

/// RAII guard timing one interval. On drop it adds elapsed nanoseconds to the
/// accumulator. The sum of concurrent waits can exceed wall time, so
/// `--stalls` can report more than 100%.
pub(crate) struct WaitSpan {
    counter: &'static AtomicU64,
    start: std::time::Instant,
}

impl Drop for WaitSpan {
    fn drop(&mut self) {
        let ns = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.counter.fetch_add(ns, Ordering::Relaxed);
    }
}

/// Time an interval into a field of [`WAIT`] or [`BUSY`]. The guard records
/// elapsed time on drop.
#[must_use]
pub(crate) fn wait_span(counter: &'static AtomicU64) -> WaitSpan {
    WaitSpan {
        counter,
        start: std::time::Instant::now(),
    }
}

/// A nanosecond counter emitted at the measurement site.
pub(crate) struct BusyCounter(&'static str);

impl BusyCounter {
    pub(crate) const ASSEMBLE_READER: Self = Self(counter_name!(Busy, "assemble_reader"));
    pub(crate) const ASSEMBLE_READER_TOTAL: Self =
        Self(counter_name!(Busy, "assemble_reader_total"));
    pub(crate) const OCEAN_INPUT_SCAN: Self = Self(counter_name!(Busy, "ocean_input_scan"));
    pub(crate) const OCEAN_UNION: Self = Self(counter_name!(Busy, "ocean_union"));
    /// Wall time of the relation prepass thread, I/O and pipeline waits
    /// included. It overlaps the node phase and `prepass_join_wait_ns`.
    pub(crate) const PHASE12_PREPASS: Self = Self(counter_name!(Busy, "phase12_prepass"));
    pub(crate) const WAY_INDEX_POPULATE: Self = Self(counter_name!(Busy, "way_index_populate"));

    pub(crate) fn emit(self, nanos: u64) {
        emit_counter_u64(self.0, nanos);
    }
}

#[cfg(test)]
mod tests {
    use super::{BusyCounter, BusyCounters, Ordering, WaitCounters};

    #[test]
    fn timing_groups_drain_in_declaration_order() {
        let wait = WaitCounters::new();
        let busy = BusyCounters::new();
        wait.sort_open.store(42, Ordering::Relaxed);
        wait.sort_chunk_write.store(7, Ordering::Relaxed);
        busy.phase12_drain.store(9, Ordering::Relaxed);
        busy.phase12_node_blocks.store(18, Ordering::Relaxed);

        let mut emitted = Vec::new();
        wait.drain(|name, value| emitted.push((name, value)));
        busy.drain(|name, value| emitted.push((name, value)));
        wait.drain(|name, value| emitted.push((name, value)));
        busy.drain(|name, value| emitted.push((name, value)));
        assert_eq!(
            emitted,
            [
                ("sort_chunk_write_wait_ns", 7),
                ("sort_open_wait_ns", 42),
                ("phase12_node_blocks_ns", 18),
                ("phase12_drain_ns", 9),
            ]
        );
    }

    #[test]
    fn immediate_busy_counters_keep_their_wire_names() {
        assert_eq!(BusyCounter::ASSEMBLE_READER.0, "assemble_reader_ns");
        assert_eq!(
            BusyCounter::ASSEMBLE_READER_TOTAL.0,
            "assemble_reader_total_ns"
        );
        assert_eq!(BusyCounter::OCEAN_UNION.0, "ocean_union_ns");
        assert_eq!(BusyCounter::PHASE12_PREPASS.0, "phase12_prepass_ns");
        assert_eq!(BusyCounter::WAY_INDEX_POPULATE.0, "way_index_populate_ns");
    }
}
