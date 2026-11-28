use std::sync::atomic::{AtomicU64, Ordering};

use smallvec::SmallVec;

use crate::shortbread::Layer;
use crate::sort::{self, LayerZoom, PerLayerZoom};
use crate::telemetry::{emit_counter_u64, emit_counter_usize, layer_stats_enabled};
use crate::tiling::{MAX_ZOOM, TileId};

pub(super) const TILE_OVERSIZE_WARN_BYTES: u64 = 500 * 1024;
pub(super) const TILE_OVERSIZE_SEVERE_BYTES: u64 = 1024 * 1024;
pub(super) const TILE_OVERSIZE_TOP_N: usize = 10;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MissingRefStats {
    pub(super) missing_way_node_refs: u64,
    pub(super) ways_with_missing_node_refs: u64,
    pub(super) missing_relation_way_refs: u64,
    pub(super) relations_with_missing_way_refs: u64,
    pub(super) relation_non_way_members: u64,
    pub(super) relation_nested_members: u64,
}

#[derive(Debug, Default)]
pub(super) struct MissingRefStatsAtomic {
    pub(super) missing_way_node_refs: AtomicU64,
    pub(super) ways_with_missing_node_refs: AtomicU64,
    pub(super) missing_relation_way_refs: AtomicU64,
    pub(super) relations_with_missing_way_refs: AtomicU64,
    pub(super) relation_non_way_members: AtomicU64,
    pub(super) relation_nested_members: AtomicU64,
}

impl MissingRefStatsAtomic {
    pub(super) fn record_way_missing_nodes(&self, missing_refs: usize) {
        self.missing_way_node_refs
            .fetch_add(missing_refs as u64, Ordering::Relaxed);
        self.ways_with_missing_node_refs
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_relation_missing_way_ref(&self) {
        self.missing_relation_way_refs
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_relation_with_missing_way_refs(&self) {
        self.relations_with_missing_way_refs
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_relation_non_way_member(&self) {
        self.relation_non_way_members
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_relation_nested_member(&self) {
        self.relation_nested_members.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> MissingRefStats {
        MissingRefStats {
            missing_way_node_refs: self.missing_way_node_refs.load(Ordering::Relaxed),
            ways_with_missing_node_refs: self.ways_with_missing_node_refs.load(Ordering::Relaxed),
            missing_relation_way_refs: self.missing_relation_way_refs.load(Ordering::Relaxed),
            relations_with_missing_way_refs: self
                .relations_with_missing_way_refs
                .load(Ordering::Relaxed),
            relation_non_way_members: self.relation_non_way_members.load(Ordering::Relaxed),
            relation_nested_members: self.relation_nested_members.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
fn missing_ref_summary_lines(summary: MissingRefStats) -> [String; 6] {
    [
        format!("missing_way_node_refs={}", summary.missing_way_node_refs),
        format!(
            "ways_with_missing_node_refs={}",
            summary.ways_with_missing_node_refs
        ),
        format!(
            "missing_relation_way_refs={}",
            summary.missing_relation_way_refs
        ),
        format!(
            "relations_with_missing_way_refs={}",
            summary.relations_with_missing_way_refs
        ),
        format!(
            "relation_non_way_members={}",
            summary.relation_non_way_members
        ),
        format!(
            "relation_nested_members={}",
            summary.relation_nested_members
        ),
    ]
}

/// Phase12 statistics returned alongside the sort writer.
pub(super) struct Phase12Stats {
    /// The paths this run actually took, captured where they are chosen
    /// rather than re-derived downstream. Assemble writes them into archive
    /// provenance, and a re-derivation there could disagree with what
    /// actually ran.
    pub(super) effective: crate::provenance::Effective,
    pub(super) node_count: u64,
    pub(super) way_count: u64,
    pub(super) rel_count: u64,
    pub(super) node_store_stats: Option<(u64, usize)>,
    pub(super) max_way_inflight_bytes: usize,
    pub(super) max_rel_inflight_bytes: usize,
    pub(super) relation_blocks_buffered: usize,
    pub(super) relation_blocks_bytes: usize,
    pub(super) relation_blocks_spilled: bool,
    pub(super) relation_plan_needed_ways: usize,
    pub(super) relation_plan_superset_ways: usize,
    pub(super) way_members_marked: u64,
    pub(super) way_pins_marked: u64,
    pub(super) missing_refs: MissingRefStats,
    pub(super) sort_records: u64,
    pub(super) sort_record_bytes: u64,
    pub(super) layer_records: [u64; crate::shortbread::Layer::count()],
    pub(super) layer_bytes: [u64; crate::shortbread::Layer::count()],
    pub(super) layer_zoom_records: PerLayerZoom<u64>,
    pub(super) layer_zoom_bytes: PerLayerZoom<u64>,
    pub(super) fanout_stats: FanoutStats,
}

impl Phase12Stats {
    /// Emit the node-store node and group counts when a store was built.
    pub(super) fn emit_node_store_counters(&self) {
        if let Some((nodes, groups)) = self.node_store_stats {
            emit_counter_u64("node_store_nodes", nodes);
            emit_counter_usize("node_store_groups", groups);
        }
    }

    /// Emit PBF element counts, sort volume, and record and payload-byte
    /// totals for layers with records. Those layer totals are independent
    /// of the optional per-zoom breakdown. See `ELIVAGAR_LAYER_STATS` in
    /// `reference/cli.md`.
    pub(super) fn emit_counters(&self) {
        emit_counter_u64("sort_records", self.sort_records);
        emit_counter_u64("sort_record_bytes", self.sort_record_bytes);
        emit_counter_u64("phase12_nodes", self.node_count);
        emit_counter_u64("phase12_ways", self.way_count);
        emit_counter_u64("phase12_relations", self.rel_count);
        if let Some(records_per_way_x10) = self
            .sort_records
            .saturating_mul(10)
            .checked_div(self.way_count)
        {
            emit_counter_u64("records_per_way_x10", records_per_way_x10);
        }
        let layer_stats = layer_stats_enabled();
        for (i, (&recs, &bytes)) in self
            .layer_records
            .iter()
            .zip(self.layer_bytes.iter())
            .enumerate()
        {
            if recs > 0
                && let Some(&layer) = Layer::ALL.get(i)
            {
                let name = layer.name();
                emit_counter_u64(&format!("sort_layer_{name}_records"), recs);
                emit_counter_u64(&format!("sort_layer_{name}_bytes"), bytes);
                if !layer_stats {
                    continue;
                }
                for z in 0..=MAX_ZOOM {
                    let idx = LayerZoom::new(layer, z).expect("profile zoom");
                    let zr = self.layer_zoom_records[idx];
                    let zb = self.layer_zoom_bytes[idx];
                    if zr > 0 {
                        emit_counter_u64(&format!("sort_layer_{name}_z{z}_records"), zr);
                    }
                    if zb > 0 {
                        emit_counter_u64(&format!("sort_layer_{name}_z{z}_bytes"), zb);
                    }
                    self.fanout_stats.emit_zoom_counters(idx, zr, zb);
                }
                self.fanout_stats.emit_threshold_counters(layer);
            }
        }
        self.fanout_stats.emit_top_capped_counters();
    }

    /// Emit the way and relation in-flight byte high-water marks, relation
    /// buffering and spill metrics, relation-plan and way-marking counts,
    /// and missing references and other relation member diagnostics.
    pub(super) fn emit_resource_counters(&self) {
        emit_counter_usize("max_way_inflight_bytes", self.max_way_inflight_bytes);
        emit_counter_usize("max_rel_inflight_bytes", self.max_rel_inflight_bytes);
        emit_counter_usize("relation_blocks_buffered", self.relation_blocks_buffered);
        emit_counter_usize("relation_blocks_bytes", self.relation_blocks_bytes);
        emit_counter_usize(
            "relation_blocks_spilled",
            usize::from(self.relation_blocks_spilled),
        );
        emit_counter_usize("relation_plan_needed_ways", self.relation_plan_needed_ways);
        emit_counter_usize(
            "relation_plan_superset_ways",
            self.relation_plan_superset_ways,
        );
        emit_counter_u64("way_members_marked", self.way_members_marked);
        emit_counter_u64("way_pins_marked", self.way_pins_marked);
        emit_counter_u64(
            "missing_way_node_refs",
            self.missing_refs.missing_way_node_refs,
        );
        emit_counter_u64(
            "ways_with_missing_node_refs",
            self.missing_refs.ways_with_missing_node_refs,
        );
        emit_counter_u64(
            "missing_relation_way_refs",
            self.missing_refs.missing_relation_way_refs,
        );
        emit_counter_u64(
            "relations_with_missing_way_refs",
            self.missing_refs.relations_with_missing_way_refs,
        );
        emit_counter_u64(
            "relation_non_way_members",
            self.missing_refs.relation_non_way_members,
        );
        emit_counter_u64(
            "relation_nested_members",
            self.missing_refs.relation_nested_members,
        );
    }
}

// ---------------------------------------------------------------------------
// Fanout distribution stats - tiles touched per feature per (layer, zoom)
// ---------------------------------------------------------------------------

/// Number of log2 histogram buckets for tiles-touched distribution.
/// Bucket 0: 1 tile, 1: 2, 2: 3-4, 3: 5-8, ..., 11: 1025+.
pub(super) const FANOUT_HIST_BUCKETS: usize = 12;

/// Per-(layer, zoom) tiles-touched distribution. Accumulated sequentially
/// (drain thread for ways, reduce for relations).
pub(crate) struct FanoutStats {
    /// Max tiles touched by any single feature.
    pub(super) max_tiles: PerLayerZoom<u32>,
    /// Total features that emitted at least one record.
    pub(super) feature_count: PerLayerZoom<u64>,
    /// Sum of tiles touched (for mean).
    pub(super) sum_tiles: PerLayerZoom<u64>,
    /// Log2 histogram for each layer and zoom.
    pub(super) hist: PerLayerZoom<[u32; FANOUT_HIST_BUCKETS]>,
    /// Polygon matches suppressed at this zoom by their fanout cap, one per
    /// match whatever its world copies and components.
    pub(super) capped_features: PerLayerZoom<u64>,
    /// Sum of the suppressed matches' distinct buffered cover tiles: candidate
    /// tiles, not records, since components overlapping one tile each emit.
    pub(super) capped_tiles: PerLayerZoom<u64>,
    /// Top capped features by bbox tile count.
    pub(super) top_capped: Vec<CapEvent>,
}

/// One polygon match suppressed by its layer's fanout cap at one zoom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CapEvent {
    pub(crate) at: LayerZoom,
    /// Distinct buffered bbox cover tiles over the match's shapes at that
    /// zoom. Past the first overflow it can be at or below the cap: the
    /// cutoff suppresses every deeper zoom.
    pub(crate) bbox_tiles: u64,
    pub(crate) osm_id: u64,
}

impl FanoutStats {
    pub(crate) fn new() -> Self {
        Self {
            max_tiles: PerLayerZoom::default(),
            feature_count: PerLayerZoom::default(),
            sum_tiles: PerLayerZoom::default(),
            hist: PerLayerZoom::from_fn(|| [0; FANOUT_HIST_BUCKETS]),
            capped_features: PerLayerZoom::default(),
            capped_tiles: PerLayerZoom::default(),
            top_capped: Vec::new(),
        }
    }

    /// Record that a single feature touched `tiles` tiles at (layer, zoom).
    pub(super) fn record(&mut self, idx: LayerZoom, tiles: u32) {
        if tiles == 0 {
            return;
        }
        if tiles > self.max_tiles[idx] {
            self.max_tiles[idx] = tiles;
        }
        self.feature_count[idx] += 1;
        self.sum_tiles[idx] += u64::from(tiles);
        // ceil(log2(tiles)), with counts above 1024 sharing the last bucket.
        let bucket = if tiles <= 2 {
            (tiles - 1) as usize
        } else {
            let b = (u32::BITS - (tiles - 1).leading_zeros()) as usize;
            b.min(FANOUT_HIST_BUCKETS - 1)
        };
        self.hist[idx][bucket] += 1;
    }

    #[cfg(test)]
    pub(crate) fn capped_at(&self, at: LayerZoom) -> (u64, u64) {
        (self.capped_features[at], self.capped_tiles[at])
    }

    /// Record that a polygon match was suppressed at (layer, zoom) by its
    /// fanout cap, with the match's distinct buffered cover tile count there.
    pub(crate) fn record_cap(&mut self, event: CapEvent) {
        let CapEvent { at, bbox_tiles, .. } = event;
        self.capped_features[at] += 1;
        self.capped_tiles[at] += bbox_tiles;
        // Track top 10 capped features by bbox tile count.
        const TOP_N: usize = 10;
        if self.top_capped.len() < TOP_N
            || bbox_tiles > self.top_capped.last().map_or(0, |e| e.bbox_tiles)
        {
            self.top_capped.push(event);
            self.top_capped
                .sort_unstable_by_key(|e| std::cmp::Reverse(e.bbox_tiles));
            self.top_capped.truncate(TOP_N);
        }
    }

    /// Merge another FanoutStats into self.
    pub(super) fn merge(&mut self, other: &Self) {
        for (left, right) in self.max_tiles.iter_mut().zip(other.max_tiles.iter()) {
            if *right > *left {
                *left = *right;
            }
        }
        for (left, right) in self
            .feature_count
            .iter_mut()
            .zip(other.feature_count.iter())
        {
            *left += *right;
        }
        for (left, right) in self.sum_tiles.iter_mut().zip(other.sum_tiles.iter()) {
            *left += *right;
        }
        for (left, right) in self
            .capped_features
            .iter_mut()
            .zip(other.capped_features.iter())
        {
            *left += *right;
        }
        for (left, right) in self.capped_tiles.iter_mut().zip(other.capped_tiles.iter()) {
            *left += *right;
        }
        for (left, right) in self.hist.iter_mut().zip(other.hist.iter()) {
            for (left_bucket, right_bucket) in left.iter_mut().zip(right.iter()) {
                *left_bucket += *right_bucket;
            }
        }
        // Merge top capped: combine, sort, truncate.
        self.top_capped.extend_from_slice(&other.top_capped);
        self.top_capped
            .sort_unstable_by_key(|e| std::cmp::Reverse(e.bbox_tiles));
        self.top_capped.truncate(10);
    }

    /// Compute a percentile (0.0-1.0) from the histogram for a given (layer, zoom).
    /// Returns the upper bound of the bucket containing the percentile,
    /// capped at max_tiles to avoid reporting a percentile above the actual max.
    pub(super) fn percentile(&self, idx: LayerZoom, p: f64) -> u32 {
        let total = self.feature_count[idx];
        if total == 0 {
            return 0;
        }
        let max = self.max_tiles[idx];
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let target = (total as f64 * p).ceil() as u64;
        let mut cumulative: u64 = 0;
        for (b, &n) in self.hist[idx].iter().enumerate().take(FANOUT_HIST_BUCKETS) {
            cumulative += u64::from(n);
            if cumulative >= target {
                let upper = match b {
                    0 => 1,
                    1 => 2,
                    _ if b >= FANOUT_HIST_BUCKETS - 1 => max,
                    _ => 1u32 << b,
                };
                return upper.min(max);
            }
        }
        max
    }

    /// Sum from the bucket containing `threshold` through the final bucket.
    /// The count includes the entire starting bucket. Thresholds above 2048
    /// select no bucket, even though the final bucket includes larger counts.
    pub(super) fn features_above(&self, idx: LayerZoom, threshold: u32) -> u64 {
        if self.feature_count[idx] == 0 {
            return 0;
        }
        // Use the threshold's ceil(log2) bucket index without the cap.
        let start_bucket = if threshold <= 1 {
            0
        } else if threshold <= 2 {
            1
        } else {
            (u32::BITS - (threshold - 1).leading_zeros()) as usize
        };
        self.hist[idx]
            .iter()
            .take(FANOUT_HIST_BUCKETS)
            .skip(start_bucket)
            .map(|&n| u64::from(n))
            .sum()
    }

    /// Emit fanout percentiles, maxima, and cap totals by layer and zoom.
    /// The cap totals include estimated tiles and payload bytes avoided.
    fn emit_zoom_counters(&self, idx: LayerZoom, records: u64, bytes: u64) {
        let name = idx.layer().name();
        let z = idx.zoom();
        let max = self.max_tiles[idx];
        if max > 0 {
            emit_counter_u64(
                &format!("sort_layer_{name}_z{z}_fanout_p50"),
                u64::from(self.percentile(idx, 0.50)),
            );
            emit_counter_u64(
                &format!("sort_layer_{name}_z{z}_fanout_p95"),
                u64::from(self.percentile(idx, 0.95)),
            );
            emit_counter_u64(
                &format!("sort_layer_{name}_z{z}_fanout_p99"),
                u64::from(self.percentile(idx, 0.99)),
            );
            emit_counter_u64(
                &format!("sort_layer_{name}_z{z}_fanout_max"),
                u64::from(max),
            );
        }
        let cf = self.capped_features[idx];
        let ct = self.capped_tiles[idx];
        if cf > 0 {
            emit_counter_u64(&format!("fanout_capped_features_{name}_z{z}"), cf);
            emit_counter_u64(&format!("fanout_capped_tiles_{name}_z{z}"), ct);
            // A rough scale, not avoided sort volume: candidate tiles times
            // the mean record size, blind to how many components or how
            // little geometry would have reached each tile.
            let avg_bytes = bytes.checked_div(records).unwrap_or(0);
            emit_counter_u64(
                &format!("fanout_capped_bytes_estimated_{name}_z{z}"),
                ct.saturating_mul(avg_bytes),
            );
        }
    }

    /// Emit histogram-based counts at fanout thresholds by layer and zoom.
    fn emit_threshold_counters(&self, layer: Layer) {
        let name = layer.name();
        for thresh in [128u32, 512, 2048] {
            for z in 0..=MAX_ZOOM {
                let idx = LayerZoom::new(layer, z).expect("profile zoom");
                let n = self.features_above(idx, thresh);
                if n > 0 {
                    emit_counter_u64(&format!("sort_layer_{name}_z{z}_above_{thresh}"), n);
                }
            }
        }
    }

    /// Emit the largest capped features even with the zoom breakdown disabled.
    fn emit_top_capped_counters(&self) {
        for (rank, event) in self.top_capped.iter().enumerate() {
            let prefix = format!("fanout_capped_top_{}", rank + 1);
            emit_counter_u64(&format!("{prefix}_osm_id"), event.osm_id);
            emit_counter_u64(
                &format!("{prefix}_layer"),
                u64::from(event.at.layer() as u8),
            );
            emit_counter_u64(&format!("{prefix}_zoom"), u64::from(event.at.zoom()));
            emit_counter_u64(&format!("{prefix}_bbox_tiles"), event.bbox_tiles);
        }
    }
}

/// Count distinct tiles per (layer, zoom) for a single feature's payload records.
pub(super) fn record_fanout_from_payload_records(
    records: &[sort::PayloadRef],
    stats: &mut FanoutStats,
) {
    let mut keys: SmallVec<[sort::SortKey; 16]> = records.iter().map(|record| record.key).collect();
    keys.sort_unstable();
    // The low byte is paint rank. All ranks in one tile and layer count once.
    keys.dedup_by_key(|key| key.raw() >> 8);

    let mut counts: SmallVec<[(LayerZoom, u32); 8]> = SmallVec::new();
    for key in keys {
        let Some(layer_zoom) = LayerZoom::of_key(key) else {
            continue;
        };
        if let Some(entry) = counts.iter_mut().find(|e| e.0 == layer_zoom) {
            entry.1 += 1;
        } else {
            counts.push((layer_zoom, 1));
        }
    }
    for &(at, tiles) in &counts {
        stats.record(at, tiles);
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct OversizeTile {
    pub(super) tile_id: TileId,
    pub(super) bytes: u64,
}

impl Default for OversizeTile {
    /// An empty slot: zero bytes, so any real tile displaces it and reports
    /// skip it. The tile is a placeholder, never read for a zero-byte slot.
    fn default() -> Self {
        Self {
            tile_id: TileId::ZERO,
            bytes: 0,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct TileSizeDiagnostics {
    pub(super) total_tile_bytes: u64,
    pub(super) max_tile: OversizeTile,
    pub(super) oversize_warn_count: u64,
    pub(super) oversize_severe_count: u64,
    pub(super) top_oversized: [OversizeTile; TILE_OVERSIZE_TOP_N],
}

impl TileSizeDiagnostics {
    /// Emit total and mean tile bytes, the largest tile's size and location,
    /// counts above the two size thresholds, and a ranked sample by size.
    pub(super) fn emit_counters(&self, tiles_written: u64) {
        emit_counter_u64("tile_bytes_total", self.total_tile_bytes);
        emit_counter_u64(
            "tile_bytes_avg",
            self.total_tile_bytes
                .checked_div(tiles_written)
                .unwrap_or(0),
        );
        emit_counter_u64("tile_max_bytes", self.max_tile.bytes);
        if self.max_tile.bytes > 0 {
            let (z, x, y) = self.max_tile.tile_id.coord();
            emit_counter_u64("tile_max_z", u64::from(z));
            emit_counter_u64("tile_max_x", u64::from(x));
            emit_counter_u64("tile_max_y", u64::from(y));
        }
        emit_counter_u64("oversize_tiles_warn", self.oversize_warn_count);
        emit_counter_u64("oversize_tiles_severe", self.oversize_severe_count);
        for (i, t) in self.top_oversized.iter().enumerate() {
            if t.bytes == 0 {
                continue;
            }
            let (z, x, y) = t.tile_id.coord();
            let prefix = format!("oversize_top_{}", i + 1);
            emit_counter_u64(&format!("{prefix}_z"), u64::from(z));
            emit_counter_u64(&format!("{prefix}_x"), u64::from(x));
            emit_counter_u64(&format!("{prefix}_y"), u64::from(y));
            emit_counter_u64(&format!("{prefix}_bytes"), t.bytes);
        }
    }
}

pub(super) fn insert_top_oversized(
    top: &mut [OversizeTile; TILE_OVERSIZE_TOP_N],
    tile: OversizeTile,
) {
    let mut pos = None;
    for (i, t) in top.iter().enumerate() {
        if tile.bytes > t.bytes {
            pos = Some(i);
            break;
        }
    }
    let Some(i) = pos else { return };
    for j in (i + 1..top.len()).rev() {
        top[j] = top[j - 1];
    }
    top[i] = tile;
}

pub(super) fn record_tile_size_diagnostics(
    size_diag: &mut TileSizeDiagnostics,
    tile_id: TileId,
    tile_bytes: u64,
) {
    size_diag.total_tile_bytes += tile_bytes;
    if tile_bytes > size_diag.max_tile.bytes {
        size_diag.max_tile = OversizeTile {
            tile_id,
            bytes: tile_bytes,
        };
    }
    if tile_bytes > TILE_OVERSIZE_WARN_BYTES {
        size_diag.oversize_warn_count += 1;
    }
    if tile_bytes > TILE_OVERSIZE_SEVERE_BYTES {
        size_diag.oversize_severe_count += 1;
    }
    insert_top_oversized(
        &mut size_diag.top_oversized,
        OversizeTile {
            tile_id,
            bytes: tile_bytes,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fanout_histogram_uses_upper_power_of_two_bucket_bounds() {
        let idx = LayerZoom::new(Layer::Buildings, MAX_ZOOM).expect("profile zoom");
        let mut stats = FanoutStats::new();
        for tiles in [0, 1, 2, 3, 4, 5, 8, 9, 1024, 1025, 2048, 2049] {
            stats.record(idx, tiles);
        }

        assert_eq!(stats.hist[idx], [1, 1, 2, 2, 1, 0, 0, 0, 0, 0, 1, 3]);
        assert_eq!(stats.feature_count[idx], 11);
        assert_eq!(stats.percentile(idx, 1.0), 2049);
        assert_eq!(stats.features_above(idx, 2048), 3);
    }

    #[test]
    fn fanout_counts_distinct_tiles_per_feature_layer_and_zoom() {
        let record = |tile, layer, rank| sort::PayloadRef {
            key: sort::SortKey::new(TileId::new(tile).expect("valid tile id"), layer, rank),
            offset: 0,
            len: 0,
        };
        let buildings = Layer::Buildings;
        let water = Layer::WaterPolygons;
        let first = record(1, buildings, 0);
        let records = [
            first,
            record(2, buildings, 0),
            record(1, water, 0),
            record(5, buildings, 0),
            record(1, buildings, 1),
            first,
        ];
        let mut stats = FanoutStats::new();
        record_fanout_from_payload_records(&records, &mut stats);
        record_fanout_from_payload_records(&[first], &mut stats);

        let buildings_z1 = LayerZoom::new(buildings, 1).expect("profile zoom");
        let buildings_z2 = LayerZoom::new(buildings, 2).expect("profile zoom");
        let water_z1 = LayerZoom::new(water, 1).expect("profile zoom");
        assert_eq!(stats.feature_count[buildings_z1], 2);
        assert_eq!(stats.max_tiles[buildings_z1], 2);
        assert_eq!(stats.sum_tiles[buildings_z1], 3);
        assert_eq!(stats.hist[buildings_z1][..2], [1, 1]);
        assert_eq!(stats.sum_tiles[buildings_z2], 1);
        assert_eq!(stats.sum_tiles[water_z1], 1);
    }

    #[test]
    fn missing_ref_stats_accumulates_and_snapshots() {
        let stats = MissingRefStatsAtomic::default();
        stats.record_way_missing_nodes(3);
        stats.record_way_missing_nodes(2);
        stats.record_relation_missing_way_ref();
        stats.record_relation_missing_way_ref();
        stats.record_relation_with_missing_way_refs();
        stats.record_relation_non_way_member();
        stats.record_relation_nested_member();

        let snap = stats.snapshot();
        assert_eq!(snap.missing_way_node_refs, 5);
        assert_eq!(snap.ways_with_missing_node_refs, 2);
        assert_eq!(snap.missing_relation_way_refs, 2);
        assert_eq!(snap.relations_with_missing_way_refs, 1);
        assert_eq!(snap.relation_non_way_members, 1);
        assert_eq!(snap.relation_nested_members, 1);
    }

    #[test]
    fn missing_ref_summary_lines_include_all_counters() {
        let lines = missing_ref_summary_lines(MissingRefStats {
            missing_way_node_refs: 5,
            ways_with_missing_node_refs: 2,
            missing_relation_way_refs: 3,
            relations_with_missing_way_refs: 1,
            relation_non_way_members: 4,
            relation_nested_members: 2,
        });
        assert_eq!(
            lines,
            [
                "missing_way_node_refs=5".to_string(),
                "ways_with_missing_node_refs=2".to_string(),
                "missing_relation_way_refs=3".to_string(),
                "relations_with_missing_way_refs=1".to_string(),
                "relation_non_way_members=4".to_string(),
                "relation_nested_members=2".to_string(),
            ]
        );
    }

    #[test]
    fn missing_ref_summary_omitted_when_phase12_is_skipped() {
        let maybe_summary: Option<MissingRefStats> = None;
        let lines: Vec<String> = maybe_summary
            .map(missing_ref_summary_lines)
            .into_iter()
            .flatten()
            .collect();
        assert!(
            lines.is_empty(),
            "skip/resume paths without phase12 stats should emit no missing-ref metrics"
        );
    }

    #[test]
    fn oversize_top_list_keeps_largest_tiles_sorted() {
        let mut top = [OversizeTile::default(); TILE_OVERSIZE_TOP_N];
        insert_top_oversized(
            &mut top,
            OversizeTile {
                tile_id: TileId::at(1, 0, 0),
                bytes: 100,
            },
        );
        insert_top_oversized(
            &mut top,
            OversizeTile {
                tile_id: TileId::at(1, 1, 0),
                bytes: 900,
            },
        );
        insert_top_oversized(
            &mut top,
            OversizeTile {
                tile_id: TileId::at(1, 1, 1),
                bytes: 500,
            },
        );

        assert_eq!(top[0].bytes, 900);
        assert_eq!(top[1].bytes, 500);
        assert_eq!(top[2].bytes, 100);
    }

    #[test]
    fn tile_size_diag_thresholds_are_strictly_greater_than_boundaries() {
        let mut diag = TileSizeDiagnostics::default();
        let warn = TILE_OVERSIZE_WARN_BYTES;
        let severe = TILE_OVERSIZE_SEVERE_BYTES;

        record_tile_size_diagnostics(&mut diag, TileId::at(0, 0, 0), warn);
        assert_eq!(diag.oversize_warn_count, 0);
        assert_eq!(diag.oversize_severe_count, 0);

        record_tile_size_diagnostics(&mut diag, TileId::at(1, 0, 0), warn + 1);
        assert_eq!(diag.oversize_warn_count, 1);
        assert_eq!(diag.oversize_severe_count, 0);

        record_tile_size_diagnostics(&mut diag, TileId::at(2, 0, 0), severe);
        assert_eq!(diag.oversize_warn_count, 2);
        assert_eq!(diag.oversize_severe_count, 0);

        record_tile_size_diagnostics(&mut diag, TileId::at(3, 0, 0), severe + 1);
        assert_eq!(diag.oversize_warn_count, 3);
        assert_eq!(diag.oversize_severe_count, 1);
    }
}
