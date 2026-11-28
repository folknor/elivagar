//! Sidecar telemetry for the tile generation pipeline.
//!
//! Brokkr creates a FIFO for each bench child and passes its path in
//! `BROKKR_MARKER_FIFO`. Markers use `{timestamp_us} {NAME}\n` and counters
//! use `{timestamp_us} @{name}={value}\n`. Brokkr drops counter lines whose
//! value fails to parse as `i64`. The channel carries integers only.
//!
//! Stamps are boot-clock microseconds since process start, each line goes out
//! in one non-blocking write, and undelivered lines are counted; the `fifo`
//! module doc states the clock, delivery and host rules. An unset
//! `BROKKR_MARKER_FIFO` silently disables writes, and the channel exists on
//! Linux only.
//!
//! [`Phase`] defines the four phases of [`crate::pipeline::run`] (`PHASE12`,
//! `OCEAN`, `SORT`, and `ASSEMBLE`) and their `_START` and `_END` markers.
//! Each marker opens a segment in Brokkr's phase summaries. `--durations`
//! pairs matching starts and ends. Report other observations as counters.
//!
//! [`wait_span`] adds elapsed nanoseconds to its accumulator on drop.
//! Wait counters use `*_wait_ns`. `brokkr sidecar --stalls` takes the maximum
//! observed value per name and reports it against wall time. Busy counters
//! use `*_ns` and are excluded from that rollup. Counter declarations supply
//! the suffix from the counter kind.
//!
//! [`emit_run_counters`] drains the process-global wait, busy, ring-cap,
//! rect-cut route, multipolygon, and OSM accumulators at run end.
//! `pipeline::run` and `pipeline::ocean_build` reset these and the ocean and
//! sort accumulators at entry and drain them at the end. Run pipeline
//! calls sequentially. [`emit_alloc_boundary`] snapshots glibc heap usage at
//! run and phase boundaries.

mod allocator;
mod counters;
mod fifo;

pub(crate) use allocator::emit_alloc_boundary;
pub(crate) use counters::{
    BUSY, BusyCounter, MULTIPOLYGON, OSM_LINE, OSM_POLYGON, OSM_WAY, PyramidProducer, WAIT,
    emit_run_counters, layer_stats_enabled, record_pyramid_stats, reset_run_counters, wait_span,
};
pub(crate) use fifo::{Phase, emit_counter, emit_counter_u64, emit_counter_usize, emit_fifo_drops};
