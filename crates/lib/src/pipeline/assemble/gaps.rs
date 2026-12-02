//! The addresses between encoded tiles: artifact run copies and computed
//! full-fill runs, planned around each slot's surviving encoded tiles.
//!
//! Both sources hold ocean only, and they never meet: the artifact serves the
//! tiles its band leaves to it, the computed passes fill only the tiles they
//! own. A gap is planned from both and the two item lists merged by address.

use std::collections::BTreeMap;

use crate::ocean::fills::{FillCursor, FillSpans};
use crate::shortbread::Layer;
use crate::tiling::{MAX_ZOOM, TileId};

use super::super::{PipelineError, TileContract};
use super::artifact::{ArtifactPartitionCtx, artifact_run_copy_items};
use super::encode::encode_pending_tile;
use super::{EncodedTile, PartitionItem, RawBatch, RunPayload};

/// What fills a slot's gaps.
#[derive(Clone, Copy)]
pub(super) struct GapSources<'a> {
    pub(super) artifact: Option<&'a ArtifactPartitionCtx<'a>>,
    pub(super) fills: &'a FillSpans,
}

impl<'a> GapSources<'a> {
    #[cfg(test)]
    pub(super) fn artifact(artifact: &'a ArtifactPartitionCtx<'a>) -> Self {
        static NO_FILLS: FillSpans = FillSpans::EMPTY;
        Self {
            artifact: Some(artifact),
            fills: &NO_FILLS,
        }
    }

    fn is_empty(&self) -> bool {
        self.artifact.is_none() && self.fills.is_empty()
    }

    /// Whether anything fills some address of `[start, end)`.
    pub(super) fn meets(&self, start: u64, end: u64) -> bool {
        self.artifact
            .is_some_and(|artifact| !artifact.ocean.runs_in(start, end).is_empty())
            || self.fills.meets(start, end)
    }

    /// The run items covering `[start, end)`, in address order.
    pub(super) fn items(&self, start: u64, end: u64) -> Result<Vec<PartitionItem>, PipelineError> {
        let artifact = match self.artifact {
            Some(artifact) => artifact_run_copy_items(start, end, artifact)?,
            None => Vec::new(),
        };
        let mut fills = self.fills.clipped(start, end).peekable();
        if fills.peek().is_none() {
            return Ok(artifact);
        }
        let mut items = Vec::with_capacity(artifact.len());
        let mut artifact = artifact.into_iter().peekable();
        loop {
            let take_fill = match (artifact.peek(), fills.peek()) {
                (None, None) => break,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (Some(item), Some(span)) => span.start < item_start(item),
            };
            if take_fill {
                let span = fills.next().expect("peeked fill span");
                items.push(PartitionItem::RunCopy {
                    tile_id: fill_tile(span.start)?,
                    run_length: span.len,
                    payload: RunPayload::Fill {
                        copies: span.copies,
                    },
                });
            } else {
                items.extend(artifact.next());
            }
        }
        Ok(items)
    }
}

fn item_start(item: &PartitionItem) -> u64 {
    match item {
        PartitionItem::Encoded(tile) => tile.tile_id.raw(),
        PartitionItem::RunCopy { tile_id, .. } => tile_id.raw(),
    }
}

fn fill_tile(raw: u64) -> Result<TileId, PipelineError> {
    TileId::new(raw)
        .filter(|tile| tile.is_profile())
        .ok_or_else(|| {
            PipelineError::internal(format!("fill span id {raw} lies beyond z{MAX_ZOOM}"))
        })
}

/// Where gap filling stands within one partition or piece: every address
/// below `next` has been planned, and `end` is the exclusive end of the
/// range this reader owns.
pub(super) struct GapCursor {
    pub(super) next: u64,
    pub(super) end: u64,
}

/// Interleave a batch's surviving encoded tiles with the runs that fill the
/// addresses between them. Encoded tiles the artifact owns already carry its
/// ocean layer, and encoded tiles inside a fill span already carry its fills:
/// both were added before compression.
///
/// Only encoded tiles reserve an address. A pending tile whose layers all
/// came out empty encodes to nothing, and its address falls inside a gap like
/// any other, so a tile keeps its ocean whether or not OSM content survived
/// there. On the last batch the tail up to the range end is planned and the
/// cursor closes.
pub(super) fn plan_gap_items(
    gaps: &GapSources<'_>,
    cursor: &mut GapCursor,
    encoded: Vec<EncodedTile>,
    is_last: bool,
) -> Result<Vec<PartitionItem>, PipelineError> {
    if gaps.is_empty() {
        if is_last {
            cursor.next = cursor.end;
        }
        return Ok(encoded.into_iter().map(PartitionItem::Encoded).collect());
    }
    let mut items = Vec::with_capacity(encoded.len());
    for tile in encoded {
        let id = tile.tile_id.raw();
        // Encoded ids come from this reader's own sorted input, so they are
        // strictly increasing and inside its range; anything else would make
        // the runs below overlap or reorder the writer's stream.
        if id < cursor.next || id >= cursor.end {
            return Err(PipelineError::internal(format!(
                "encoded tile {id} lies outside the unplanned partition range {}..{}",
                cursor.next, cursor.end
            )));
        }
        items.extend(gaps.items(cursor.next, id)?);
        items.push(PartitionItem::Encoded(tile));
        cursor.next = id + 1;
    }
    if is_last {
        items.extend(gaps.items(cursor.next, cursor.end)?);
        cursor.next = cursor.end;
    }
    Ok(items)
}

/// Full fills a batch of planned items stands for, copies counted: the
/// features its fill runs would have been as sort records.
pub(super) fn fill_features(items: &[PartitionItem]) -> u64 {
    items
        .iter()
        .map(|item| match item {
            PartitionItem::RunCopy {
                run_length,
                payload: RunPayload::Fill { copies },
                ..
            } => u64::from(*run_length) * u64::from(*copies),
            _ => 0,
        })
        .sum()
}

/// Appends the open tile's full fills after its drained records. Ocean is
/// the last layer and a fill sorts last within it (rank 0, the all-ones
/// feature id), so the tile's record sequence is the one the per-tile fill
/// records produced. Returns the fills appended.
pub(super) fn append_fills(
    tile: &mut RawBatch,
    fills: &FillSpans,
    cursor: &mut FillCursor,
    tile_id: TileId,
    record: &[u8],
) -> Result<u32, PipelineError> {
    let copies = cursor.copies_at(fills, tile_id.raw());
    append_copies(tile, copies, record)?;
    Ok(copies)
}

fn append_copies(tile: &mut RawBatch, copies: u32, record: &[u8]) -> Result<(), PipelineError> {
    for _ in 0..copies {
        let bytes = tile.bytes_mut();
        let start = bytes.len();
        bytes.extend_from_slice(record);
        let end = bytes.len();
        tile.push_feature_range(Layer::Ocean, 0, start..end)?;
    }
    Ok(())
}

/// Raw record bytes of `copies` fills, counted as the drain counts a
/// record (`max_assemble_tile_bytes`).
pub(super) fn fill_tile_bytes(copies: u32, record: &[u8]) -> usize {
    (copies as usize).saturating_mul(32 + record.len())
}

/// The largest fill-only tile among a batch's fill runs, in raw record
/// bytes.
pub(super) fn max_fill_run_tile_bytes(items: &[PartitionItem], record: &[u8]) -> usize {
    items
        .iter()
        .map(|item| match item {
            PartitionItem::RunCopy {
                payload: RunPayload::Fill { copies },
                ..
            } => fill_tile_bytes(*copies, record),
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

/// The payload of a fill-only tile for each zoom and copy count the spans
/// hold, encoded once by the run's own encoder from the same records a
/// fill-only tile drains, so a run of it writes the bytes each tile would.
#[derive(Default)]
pub(super) struct FillPayloads {
    by_zoom_and_copies: BTreeMap<(u8, u32), Vec<u8>>,
}

impl FillPayloads {
    pub(super) fn encode(
        fills: &FillSpans,
        contract: TileContract,
        record: &[u8],
    ) -> Result<Self, PipelineError> {
        let mut out = Self::default();
        for span in fills.spans() {
            let tile_id = fill_tile(span.start)?;
            let key = (tile_id.zoom(), span.copies);
            if out.by_zoom_and_copies.contains_key(&key) {
                continue;
            }
            let mut batch = RawBatch::default();
            batch.begin_tile(tile_id)?;
            append_copies(&mut batch, span.copies, record)?;
            // Encoding depends on the tile id only through its zoom, and the
            // artifact never owns a computed fill tile, so no artifact is
            // consulted.
            let encoded = encode_pending_tile(&batch.tile(0), contract, None)?
                .ok_or_else(|| PipelineError::internal("a full-fill tile encoded to nothing"))?;
            out.by_zoom_and_copies.insert(key, encoded.compressed);
        }
        Ok(out)
    }

    pub(super) fn get(&self, tile_id: TileId, copies: u32) -> Result<&[u8], PipelineError> {
        self.by_zoom_and_copies
            .get(&(tile_id.zoom(), copies))
            .map(Vec::as_slice)
            .ok_or_else(|| {
                PipelineError::internal(format!(
                    "no fill payload for z{} with {copies} copies",
                    tile_id.zoom()
                ))
            })
    }
}
