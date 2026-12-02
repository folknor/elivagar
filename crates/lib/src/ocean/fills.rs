//! Full-fill ocean tiles as tile-id spans instead of sort records.
//!
//! A buffered cell an ocean piece covers completely makes that cell and
//! every descendant down to the pass bottom a full tile: the buffered square,
//! feature id `FULL_FILL_FEATURE_ID`, no attributes. That record is the same
//! everywhere, and on a world build it is about 90 percent of all ocean
//! records (200.75M of 223M, 2026-11-29), so the producer does not write it
//! per tile. It records the subtree as one id range per zoom, and a pass ends
//! with a sweep into disjoint spans that each carry how many fills overlap
//! there. Assembly serves a span the way it serves artifact runs: it appends
//! the copies to every tile it encodes inside the span, and writes the
//! addresses no sort record reaches as runs of one canonical payload. The
//! encoder sees exactly the record sequence the per-tile path produced, so
//! decoded tiles do not change.
//!
//! The range arithmetic rests on the PMTiles Hilbert curve being
//! hierarchical: at `d` zooms below a tile with in-zoom index `h`, its
//! descendants are exactly the in-zoom indices `h * 4^d .. (h + 1) * 4^d`.
//! The sort partitioner relies on the same property for its prefixes, and
//! `subtree_ranges_match_the_descendant_walk` checks it.

use crate::pipeline::PipelineError;
use crate::tiling::{TileId, zoom_ids};

/// One zoom's slice of a full-fill subtree: `len` consecutive ids from
/// `start`, all at one zoom.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FillRange {
    start: u64,
    len: u32,
}

impl FillRange {
    fn end(self) -> u64 {
        self.start + u64::from(self.len)
    }
}

/// `len` consecutive ids from `start`, one zoom, each holding `copies` full
/// fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FillSpan {
    pub(crate) start: u64,
    pub(crate) len: u32,
    pub(crate) copies: u32,
}

impl FillSpan {
    pub(crate) fn end(self) -> u64 {
        self.start + u64::from(self.len)
    }
}

/// Appends the ranges of the full subtree rooted at `z/x/y`, from zoom
/// `max(z, first)` through `bottom`.
pub(crate) fn push_subtree_ranges(
    ranges: &mut Vec<FillRange>,
    z: u8,
    x: u32,
    y: u32,
    first: u8,
    bottom: u8,
) {
    let index = TileId::at(z, x, y).raw() - zoom_ids(z).0;
    for zoom in z.max(first)..=bottom {
        let depth = 2 * u32::from(zoom - z);
        // Ocean passes stop at z14, so a subtree spans at most 4^14 ids per
        // zoom.
        let len = u32::try_from(1_u64 << depth).expect("a profile subtree zoom fits u32 ids");
        ranges.push(FillRange {
            start: zoom_ids(zoom).0 + (index << depth),
            len,
        });
    }
}

/// The sort payload of one full fill, the same bytes `ocean_sink` writes
/// for a full tile: canonical feature id, the buffered square, no attributes.
pub(crate) fn full_fill_record() -> Vec<u8> {
    let mut attrs = Vec::new();
    crate::wire_format::encode_attrs_bytes(&mut attrs, &[], 0);
    let mut record = Vec::new();
    crate::geometry::poly::pyramid::with_full_tile_geometry(|geom| {
        crate::wire_format::append_feature(
            &mut record,
            super::policy::FULL_FILL_FEATURE_ID,
            geom,
            &attrs,
        );
    });
    record
}

/// Sorts `ranges` and merges the ones that abut within a zoom. Overlapping
/// ranges stay separate: each is one fill copy.
pub(crate) fn compact_ranges(ranges: &mut Vec<FillRange>) {
    ranges.sort_unstable();
    let mut out = 0usize;
    for i in 0..ranges.len() {
        let next = ranges[i];
        if out > 0 {
            let last = &mut ranges[out - 1];
            if last.end() == next.start
                && same_zoom(last.start, next.start)
                && let Some(len) = last.len.checked_add(next.len)
            {
                last.len = len;
                continue;
            }
        }
        ranges[out] = next;
        out += 1;
    }
    ranges.truncate(out);
}

fn same_zoom(a: u64, b: u64) -> bool {
    tile_zoom(a) == tile_zoom(b)
}

fn tile_zoom(raw: u64) -> u8 {
    TileId::new(raw).map_or(u8::MAX, TileId::zoom)
}

/// Disjoint full-fill spans of a run, sorted by start, never crossing a zoom
/// edge, and maximal: two abutting spans differ in zoom or copy count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FillSpans {
    spans: Vec<FillSpan>,
}

impl FillSpans {
    #[cfg(test)]
    pub(crate) const EMPTY: Self = Self { spans: Vec::new() };

    /// Sweeps possibly overlapping ranges into disjoint spans, counting the
    /// ranges over each address.
    pub(crate) fn from_ranges(mut ranges: Vec<FillRange>) -> Self {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        ranges.sort_unstable();
        let mut spans = Self::default();
        let mut open: BinaryHeap<Reverse<u64>> = BinaryHeap::new();
        let mut next = 0usize;
        let mut pos = 0u64;
        loop {
            if open.is_empty() {
                let Some(range) = ranges.get(next) else {
                    break;
                };
                pos = range.start;
            }
            while let Some(range) = ranges.get(next).filter(|range| range.start == pos) {
                open.push(Reverse(range.end()));
                next += 1;
            }
            let Some(&Reverse(first_end)) = open.peek() else {
                continue;
            };
            let seg_end = ranges
                .get(next)
                .map_or(first_end, |range| range.start.min(first_end));
            let copies = u32::try_from(open.len()).expect("fill copies fit u32");
            spans.push(pos, seg_end, copies);
            pos = seg_end;
            while open.peek().is_some_and(|&Reverse(end)| end == pos) {
                open.pop();
            }
        }
        spans
    }

    fn push(&mut self, start: u64, end: u64, copies: u32) {
        if start >= end {
            return;
        }
        let len = u32::try_from(end - start).expect("a fill span stays inside one zoom");
        if let Some(last) = self.spans.last_mut()
            && last.end() == start
            && last.copies == copies
            && same_zoom(last.start, start)
            && let Some(merged) = last.len.checked_add(len)
        {
            last.len = merged;
            return;
        }
        self.spans.push(FillSpan { start, len, copies });
    }

    /// Joins another run's spans. Passes cover disjoint zooms, so the result
    /// is the sweep of both.
    pub(crate) fn merge(self, other: Self) -> Self {
        if other.spans.is_empty() {
            return self;
        }
        if self.spans.is_empty() {
            return other;
        }
        let mut ranges: Vec<FillRange> = Vec::new();
        for span in self.spans.into_iter().chain(other.spans) {
            for _ in 0..span.copies {
                ranges.push(FillRange {
                    start: span.start,
                    len: span.len,
                });
            }
        }
        Self::from_ranges(ranges)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.spans.len()
    }

    pub(crate) fn spans(&self) -> &[FillSpan] {
        &self.spans
    }

    /// Full fill tiles the spans stand for, copies counted.
    pub(crate) fn fill_tiles(&self) -> u64 {
        self.spans
            .iter()
            .map(|span| u64::from(span.len) * u64::from(span.copies))
            .sum()
    }

    /// The spans meeting `[start, end)`, clipped to it.
    pub(crate) fn clipped(&self, start: u64, end: u64) -> impl Iterator<Item = FillSpan> + '_ {
        // An empty range meets nothing, even inside a span.
        let first = if start < end {
            self.spans.partition_point(|span| span.end() <= start)
        } else {
            self.spans.len()
        };
        self.spans[first..]
            .iter()
            .take_while(move |span| span.start < end)
            .map(move |span| {
                let lo = span.start.max(start);
                let hi = span.end().min(end);
                FillSpan {
                    start: lo,
                    len: u32::try_from(hi - lo).expect("a clipped span is no longer than its span"),
                    copies: span.copies,
                }
            })
    }

    /// Whether any span meets `[start, end)`.
    pub(crate) fn meets(&self, start: u64, end: u64) -> bool {
        self.clipped(start, end).next().is_some()
    }

    const RECORD_BYTES: usize = 16;

    /// The spans as little-endian records: start, length, copies.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.spans.len() * Self::RECORD_BYTES);
        for span in &self.spans {
            out.extend_from_slice(&span.start.to_le_bytes());
            out.extend_from_slice(&span.len.to_le_bytes());
            out.extend_from_slice(&span.copies.to_le_bytes());
        }
        out
    }

    /// Reads [`to_bytes`](Self::to_bytes) output back, refusing anything
    /// that is not a sorted, disjoint, zoom-local span list.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, PipelineError> {
        let bad = |what: &str| PipelineError::failed(format!("ocean fill span file is {what}"));
        let (records, rest) = bytes.as_chunks::<{ Self::RECORD_BYTES }>();
        if !rest.is_empty() {
            return Err(bad("truncated"));
        }
        let mut spans = Vec::with_capacity(records.len());
        let mut previous_end = 0u64;
        for record in records {
            let (start, tail) = record
                .split_first_chunk::<8>()
                .ok_or_else(|| bad("short"))?;
            let (len, copies) = tail.split_first_chunk::<4>().ok_or_else(|| bad("short"))?;
            let copies: [u8; 4] = copies.try_into().map_err(|_| bad("short"))?;
            let span = FillSpan {
                start: u64::from_le_bytes(*start),
                len: u32::from_le_bytes(*len),
                copies: u32::from_le_bytes(copies),
            };
            let (start, len, copies) = (span.start, span.len, span.copies);
            let last = start
                .checked_add(u64::from(len))
                .and_then(|end| end.checked_sub(1))
                .filter(|_| len > 0)
                .ok_or_else(|| bad("holding an empty or overflowing span"))?;
            let zoom = TileId::new(start).filter(|id| id.is_profile());
            let last_zoom = TileId::new(last).filter(|id| id.is_profile());
            if copies == 0
                || span.start < previous_end
                || zoom.is_none()
                || zoom.map(TileId::zoom) != last_zoom.map(TileId::zoom)
            {
                return Err(bad("not a sorted, disjoint, zoom-local span list"));
            }
            previous_end = span.end();
            spans.push(span);
        }
        Ok(Self { spans })
    }
}

/// A monotone reader of the copy count at increasing addresses.
pub(crate) struct FillCursor {
    next: usize,
}

impl FillCursor {
    /// A cursor for addresses from `start` on, past every span ending at or
    /// before it.
    pub(crate) fn starting_at(spans: &FillSpans, start: u64) -> Self {
        Self {
            next: spans.spans.partition_point(|span| span.end() <= start),
        }
    }

    /// Copies at `id`; calls must not decrease `id`.
    pub(crate) fn copies_at(&mut self, spans: &FillSpans, id: u64) -> u32 {
        let spans = &spans.spans;
        while self.next < spans.len() && spans[self.next].end() <= id {
            self.next += 1;
        }
        match spans.get(self.next) {
            Some(span) if span.start <= id => span.copies,
            _ => 0,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn walk(z: u8, x: u32, y: u32, first: u8, bottom: u8, out: &mut Vec<u64>) {
        if z >= first {
            out.push(TileId::at(z, x, y).raw());
        }
        if z < bottom {
            for (cx, cy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                walk(z + 1, 2 * x + cx, 2 * y + cy, first, bottom, out);
            }
        }
    }

    fn expand(ranges: &[FillRange]) -> Vec<u64> {
        let mut ids: Vec<u64> = ranges.iter().flat_map(|r| r.start..r.end()).collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn subtree_ranges_match_the_descendant_walk() {
        for &(z, x, y, first, bottom) in &[
            (0, 0, 0, 0, 6),
            (3, 5, 2, 3, 8),
            (3, 5, 2, 6, 8),
            (8, 137, 91, 10, 12),
            (12, 4000, 1234, 12, 14),
            (14, 9999, 77, 14, 14),
        ] {
            let mut ranges = Vec::new();
            push_subtree_ranges(&mut ranges, z, x, y, first, bottom);
            let mut walked = Vec::new();
            walk(z, x, y, first, bottom, &mut walked);
            walked.sort_unstable();
            assert_eq!(expand(&ranges), walked, "subtree {z}/{x}/{y}");
            let mut all = Vec::new();
            walk(z, x, y, 0, bottom, &mut all);
            assert_eq!(
                crate::geometry::poly::pyramid::full_subtree_tiles(z, bottom),
                all.len() as u64
            );
        }
    }

    #[test]
    fn sweep_counts_overlaps_and_keeps_zoom_edges() {
        let z9 = zoom_ids(9).0;
        let ranges = vec![
            FillRange {
                start: z9 - 4,
                len: 4,
            },
            FillRange { start: z9, len: 4 },
            FillRange {
                start: z9 + 2,
                len: 4,
            },
            FillRange {
                start: z9 + 2,
                len: 1,
            },
            FillRange {
                start: z9 + 20,
                len: 2,
            },
        ];
        let spans = FillSpans::from_ranges(ranges.clone());
        let got: Vec<(u64, u32, u32)> = spans
            .spans()
            .iter()
            .map(|s| (s.start + 4 - z9, s.len, s.copies))
            .collect();
        assert_eq!(
            got,
            vec![
                (0, 4, 1),
                (4, 2, 1),
                (6, 1, 3),
                (7, 1, 2),
                (8, 2, 1),
                (24, 2, 1)
            ]
        );
        let raw: u64 = ranges.iter().map(|r| u64::from(r.len)).sum();
        assert_eq!(spans.fill_tiles(), raw);
        assert_eq!(FillSpans::from_bytes(&spans.to_bytes()).unwrap(), spans);
        let clipped: Vec<FillSpan> = spans.clipped(z9 + 1, z9 + 7).collect();
        assert_eq!(clipped.first().unwrap().start, z9 + 1);
        assert_eq!(clipped.last().unwrap().end(), z9 + 6);
        assert_eq!(clipped.len(), 4);
        assert_eq!(
            spans.clipped(z9 + 3, z9 + 3).count(),
            0,
            "empty inside a span"
        );
        assert!(!spans.meets(z9 + 1, z9 + 1));
        let mut cursor = FillCursor::starting_at(&spans, 0);
        assert_eq!(cursor.copies_at(&spans, z9 - 5), 0);
        assert_eq!(cursor.copies_at(&spans, z9 + 2), 3);
        assert_eq!(cursor.copies_at(&spans, z9 + 10), 0);
        assert_eq!(cursor.copies_at(&spans, z9 + 21), 1);
        assert_eq!(cursor.copies_at(&spans, z9 + 22), 0);
        let mut late = FillCursor::starting_at(&spans, z9 + 3);
        assert_eq!(late.copies_at(&spans, z9 + 3), 2);
    }

    #[test]
    fn merging_runs_equals_sweeping_their_union() {
        let a = vec![
            FillRange { start: 5, len: 3 },
            FillRange { start: 6, len: 1 },
        ];
        let b = vec![FillRange { start: 7, len: 4 }];
        let merged = FillSpans::from_ranges(a.clone()).merge(FillSpans::from_ranges(b.clone()));
        let mut both = a;
        both.extend(b);
        assert_eq!(merged, FillSpans::from_ranges(both));
    }

    #[test]
    fn malformed_span_files_are_refused() {
        let overlapping = FillSpans {
            spans: vec![
                FillSpan {
                    start: 100,
                    len: 5,
                    copies: 1,
                },
                FillSpan {
                    start: 102,
                    len: 1,
                    copies: 1,
                },
            ],
        };
        assert!(FillSpans::from_bytes(&overlapping.to_bytes()).is_err());
        assert!(FillSpans::from_bytes(&[0; 15]).is_err());
        let zero = FillSpans {
            spans: vec![FillSpan {
                start: 1,
                len: 1,
                copies: 0,
            }],
        };
        assert!(FillSpans::from_bytes(&zero.to_bytes()).is_err());
    }
}
