//! What the ordered writer accepted, tallied once per item.

use crate::archive::PmtilesWriter;
use crate::tiling::{TileId, ZOOM_COUNT};

use super::super::PipelineError;
use super::super::stats::{
    OversizeTile, TILE_OVERSIZE_SEVERE_BYTES, TILE_OVERSIZE_TOP_N, TILE_OVERSIZE_WARN_BYTES,
    TileSizeDiagnostics, insert_top_oversized, record_tile_size_diagnostics,
};
use super::{EncodedTile, RunPayload};

/// One run as the ordered writer issues it: `run_length` addresses from
/// `tile_id`, all holding `payload`, an artifact blob or a fill-only tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RunCopy {
    pub(super) tile_id: TileId,
    pub(super) run_length: u32,
    pub(super) payload: RunPayload,
}

impl RunCopy {
    fn end(self) -> u64 {
        self.tile_id.raw() + u64::from(self.run_length)
    }
}

/// Folds the ordered copy stream into maximal runs: contiguous, one
/// payload source, one zoom. Every reader clips artifact runs and fill spans
/// to its own tile range, so a source run reaches the writer cut at each
/// partition, hot-partition piece and batch edge. Past the dedup cap each
/// `add_run` of a payload the index lacks stores the blob again, so those
/// cuts would leave the archive bytes depending on where the split target
/// put piece edges. The maximal form is unique for a given
/// address-to-payload mapping, which is what keeps a split archive
/// byte-identical to the unsplit one. A fill payload is named by its copy
/// count; with the zoom edge kept, that names one payload.
/// Non-contiguous repeats of one blob still reach the writer as separate
/// copies and are matched by content, not by `payload`; why the writer does
/// not key them by source identity is recorded at `PmtilesWriter::add_run`.
/// Zoom edges stay because the per-zoom tally attributes a run to its
/// first tile's zoom; a whole zoom fits `u32` addresses, so a merged run
/// cannot overflow its length.
#[derive(Default)]
pub(super) struct RunCopyCoalescer {
    pending: Option<RunCopy>,
}

impl RunCopyCoalescer {
    /// Absorb `next`, returning the maximal run it closes, if any.
    pub(super) fn push(&mut self, next: RunCopy) -> Option<RunCopy> {
        if let Some(run) = self.pending.as_mut()
            && run.payload == next.payload
            && run.end() == next.tile_id.raw()
            && run.tile_id.zoom() == next.tile_id.zoom()
            && let Some(length) = run.run_length.checked_add(next.run_length)
        {
            run.run_length = length;
            return None;
        }
        self.pending.replace(next)
    }

    /// The open run, which an encoded tile or the end of the stream closes.
    pub(super) fn take(&mut self) -> Option<RunCopy> {
        self.pending.take()
    }
}

/// Two accounting rules, kept apart: addressed tiles grow by a run's length,
/// while unique payload counts and bytes grow only when the writer's dedup
/// reports a new payload.
#[derive(Default)]
pub(super) struct WriteTally {
    pub(super) tiles_written: u64,
    tiles_per_zoom: [u64; ZOOM_COUNT],
    unique_per_zoom: [u64; ZOOM_COUNT],
    bytes_per_zoom: [u64; ZOOM_COUNT],
    pub(super) size_diag: TileSizeDiagnostics,
}

impl WriteTally {
    pub(super) fn write_encoded(
        &mut self,
        pmtiles: &mut PmtilesWriter,
        tile: &EncodedTile,
    ) -> Result<(), PipelineError> {
        let bytes = tile.compressed.len() as u64;
        record_tile_size_diagnostics(&mut self.size_diag, tile.tile_id, bytes);
        let unique = pmtiles.add_tile_id(tile.tile_id, &tile.compressed)?;
        self.addressed(tile.tile_id.zoom(), 1, unique, bytes);
        Ok(())
    }

    /// Copied runs never cross a zoom boundary (the artifact planner splits
    /// them there and `RunCopyCoalescer` keeps them split), so one zoom's
    /// counters take the whole run. Every address of a run has the same
    /// size, so the first `TILE_OVERSIZE_TOP_N` of them are offered to the
    /// top-N ranking; later ones lose to those earlier ties.
    pub(super) fn write_run_copy(
        &mut self,
        pmtiles: &mut PmtilesWriter,
        tile_id: TileId,
        run_length: u32,
        data: &[u8],
    ) -> Result<(), PipelineError> {
        let z = tile_id.zoom();
        let bytes = u64::try_from(data.len())
            .map_err(|_| PipelineError::internal("tile payload length exceeds u64"))?;
        let unique = pmtiles.add_run(tile_id, run_length, data)?;
        self.addressed(z, u64::from(run_length), unique, bytes);
        record_tile_size_diagnostics(&mut self.size_diag, tile_id, bytes);
        if run_length > 1 {
            let rest = u64::from(run_length - 1);
            self.size_diag.total_tile_bytes += bytes * rest;
            if bytes > TILE_OVERSIZE_WARN_BYTES {
                self.size_diag.oversize_warn_count += rest;
            }
            if bytes > TILE_OVERSIZE_SEVERE_BYTES {
                self.size_diag.oversize_severe_count += rest;
            }
            let ranked = u64::from(run_length).min(TILE_OVERSIZE_TOP_N as u64);
            for offset in 1..ranked {
                let id = TileId::new(tile_id.raw() + offset)
                    .ok_or_else(|| PipelineError::internal("run copy overflows tile ids"))?;
                insert_top_oversized(
                    &mut self.size_diag.top_oversized,
                    OversizeTile { tile_id: id, bytes },
                );
            }
        }
        Ok(())
    }

    fn addressed(&mut self, z: u8, tiles: u64, unique: bool, bytes: u64) {
        self.tiles_written += tiles;
        self.tiles_per_zoom[z as usize] += tiles;
        if unique {
            self.unique_per_zoom[z as usize] += 1;
            self.bytes_per_zoom[z as usize] += bytes;
        }
    }

    pub(super) fn print_per_zoom(&self, min_zoom: u8, max_zoom: u8) {
        eprintln!("  Per-zoom tiles (total / unique / unique MB):");
        for z in min_zoom..=max_zoom {
            let total = self.tiles_per_zoom[z as usize];
            let unique = self.unique_per_zoom[z as usize];
            let mb = self.bytes_per_zoom[z as usize] as f64 / (1024.0 * 1024.0);
            if total > 0 {
                eprintln!("    z{z:2}: {total:>8} / {unique:>8} / {mb:>7.1} MB");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiling::zoom_ids;

    fn copy(start: u64, run_length: u32, offset: u64) -> RunCopy {
        RunCopy {
            tile_id: TileId::new(start).expect("test tile id"),
            run_length,
            payload: RunPayload::Artifact(crate::archive::BlobRef { offset, length: 9 }),
        }
    }

    fn fold(stream: &[RunCopy]) -> Vec<RunCopy> {
        let mut runs = RunCopyCoalescer::default();
        let mut out: Vec<RunCopy> = stream.iter().filter_map(|&c| runs.push(c)).collect();
        out.extend(runs.take());
        out
    }

    #[test]
    fn any_cut_of_a_copy_stream_folds_to_the_same_runs() {
        let z8 = zoom_ids(8).0;
        let z9 = zoom_ids(9).0;
        // Unsplit: one run to the z8 edge, the next zoom, a payload change,
        // and a gap, each of which must stay a separate call.
        let unsplit = [
            copy(z9 - 40, 40, 0),
            copy(z9, 30, 0),
            copy(z9 + 30, 10, 1),
            copy(z9 + 41, 5, 1),
        ];
        assert_eq!(fold(&unsplit), unsplit);
        let cut = [
            copy(z9 - 40, 3, 0),
            copy(z9 - 37, 36, 0),
            copy(z9 - 1, 1, 0),
            copy(z9, 1, 0),
            copy(z9 + 1, 29, 0),
            copy(z9 + 30, 4, 1),
            copy(z9 + 34, 6, 1),
            copy(z9 + 41, 5, 1),
        ];
        assert_eq!(fold(&cut), unsplit);
        assert!(z8 < z9 - 40, "the fixture stays inside z8");
    }
}
