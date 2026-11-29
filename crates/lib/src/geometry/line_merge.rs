use rustc_hash::FxHashSet;

use super::overlay::IntPoint;

/// Maximum vertex count per output linestring. Oversized input segments are
/// split at shared vertices so all edges survive.
pub(crate) const MAX_LINE_VERTICES: usize = 6000;

use super::tile_geom::{LineEnds, PointsView, TileGeomBuf};

#[derive(Clone, Copy)]
pub(crate) struct LinePart<'a> {
    pub points: PointsView<'a>,
    pub ends: LineEnds,
}

/// Join through degree-2 nodes, except where any input endpoint is protected.
/// Protection is collected before reverse-equivalent paths are deduplicated.
/// Parts are sorted by points, then flags, before dedup and indexing, so the
/// output is a function of the input part multiset, not of its order.
pub(crate) fn merge_line_parts(
    parts: &[LinePart<'_>],
    buf: &mut LineMergeBuffers,
    out: &mut TileGeomBuf,
) {
    let mut protected = std::mem::take(&mut buf.protected);
    protected.clear();
    let mut ordered = smallvec::SmallVec::<[LinePart<'_>; 8]>::from_slice(parts);
    ordered.sort_unstable_by(|a, b| {
        a.points
            .iter()
            .cmp(b.points.iter())
            .then(a.ends.start_on_bound.cmp(&b.ends.start_on_bound))
            .then(a.ends.end_on_bound.cmp(&b.ends.end_on_bound))
    });
    buf.coords.clear();
    buf.spans.clear();
    for part in ordered {
        let to_point = |(x, y)| IntPoint::new(x, y);
        if part.ends.start_on_bound {
            protected.insert(to_point(part.points.get(0)));
        }
        if part.ends.end_on_bound {
            protected.insert(to_point(part.points.get(part.points.len() - 1)));
        }
        let start = buf.coords.len();
        buf.coords.extend(part.points.iter().map(to_point));
        buf.spans.push(Span::new(start, part.points.len()));
    }
    #[cfg(debug_assertions)]
    let input = buf.retained();
    merge_ordered_segments(&protected, buf);
    out.clear();
    emit_chains(buf, &protected, out);
    #[cfg(debug_assertions)]
    {
        let decoded: Vec<_> = out
            .view()
            .parts()
            .map(|(_, points)| points.iter().map(|(x, y)| IntPoint::new(x, y)).collect())
            .collect();
        // Reconstruction runs against the emitted output itself: valid parts
        // carry no consecutive duplicates, so `push_line` writes each witness
        // chain unchanged.
        if let Err(violation) = check_merge(
            &input,
            &buf.retained(),
            &decoded,
            &decoded,
            &buf.witness,
            &buf.chain_ends,
            &protected,
        ) {
            panic!("line merge invariant violated: {violation}");
        }
    }
    buf.protected = protected;
}

/// Write every witness chain into `out`, reading the constituent spans in
/// their recorded orientation straight from the slab.
fn emit_chains(buf: &LineMergeBuffers, protected: &FxHashSet<IntPoint>, out: &mut TileGeomBuf) {
    let mut begin = 0;
    for &end in &buf.chain_ends {
        let parts = &buf.witness[begin..end];
        let (first, first_rev) = parts[0];
        let (last, last_rev) = parts[parts.len() - 1];
        let ends = LineEnds {
            start_on_bound: protected.contains(&buf.terminal(first, first_rev)),
            end_on_bound: protected.contains(&buf.terminal(last, !last_rev)),
        };
        let points = parts
            .iter()
            .enumerate()
            .flat_map(|(n, &(idx, reversed))| buf.oriented(idx, reversed).skip(usize::from(n > 0)));
        out.push_line(points.map(|point| (point.x, point.y)), ends);
        begin = end;
    }
}

/// A retained segment: a range of [`LineMergeBuffers::coords`].
#[derive(Clone, Copy)]
struct Span {
    start: u32,
    len: u32,
}

impl Span {
    fn new(start: usize, len: usize) -> Self {
        Self {
            start: u32::try_from(start).expect("line merge slab fits in u32"),
            len: u32::try_from(len).expect("line merge segment fits in u32"),
        }
    }

    fn len(self) -> usize {
        self.len as usize
    }

    fn range(self) -> std::ops::Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

/// One segment end in the endpoint graph. Records sort by
/// `(point, seg, is_back)`; each carries its coordinate group's first record
/// and size, and whether that coordinate is protected.
#[derive(Clone, Copy)]
struct EndRec {
    point: IntPoint,
    seg: u32,
    is_back: bool,
    protected: bool,
    group_start: u32,
    group_len: u32,
}

/// Working buffers and output of [`merge_line_parts`].
///
/// `witness` records, for every output chain in order, the retained segments
/// it concatenates as `(segment index, traversed reversed)`; `chain_ends[k]`
/// is the exclusive end of chain `k` in `witness`. The witness is the
/// merger's output representation - chains are written into the tile
/// geometry from it - and it is also what lets the invariant checker see
/// which joins the merger made, rather than inferring them from output
/// shape, which cannot tell a join from a coincidence.
///
/// Segments live in one coordinate slab (`coords`) addressed by `spans`;
/// deduplication compacts `spans`, and oversized pieces are sub-spans
/// appended to it, so no segment is ever copied.
#[derive(Default)]
pub(crate) struct LineMergeBuffers {
    pub(crate) witness: Vec<(usize, bool)>,
    pub(crate) chain_ends: Vec<usize>,
    coords: Vec<IntPoint>,
    spans: Vec<Span>,
    order: Vec<u32>,
    canon_rev: Vec<bool>,
    ends: Vec<EndRec>,
    slots: Vec<u32>,
    visited: Vec<bool>,
    protected: FxHashSet<IntPoint>,
}

impl LineMergeBuffers {
    fn points(&self, idx: usize) -> &[IntPoint] {
        &self.coords[self.spans[idx].range()]
    }

    /// Segment `idx` read forward, or backward when `reversed`.
    fn oriented(&self, idx: usize, reversed: bool) -> impl Iterator<Item = IntPoint> + '_ {
        let points = self.points(idx);
        let last = points.len() - 1;
        (0..points.len()).map(move |k| points[if reversed { last - k } else { k }])
    }

    /// First point of segment `idx`, or its last when `back`.
    fn terminal(&self, idx: usize, back: bool) -> IntPoint {
        let points = self.points(idx);
        if back {
            points[points.len() - 1]
        } else {
            points[0]
        }
    }

    /// The retained segments as owned lines, for the checker and tests.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn retained(&self) -> Vec<Vec<IntPoint>> {
        (0..self.spans.len())
            .map(|idx| self.points(idx).to_vec())
            .collect()
    }

    /// The chains the witness describes, as owned lines.
    #[cfg(test)]
    pub(crate) fn merged(&self) -> Vec<Vec<IntPoint>> {
        let mut begin = 0;
        self.chain_ends
            .iter()
            .map(|&end| {
                let parts = &self.witness[begin..end];
                begin = end;
                parts
                    .iter()
                    .enumerate()
                    .flat_map(|(n, &(idx, reversed))| {
                        self.oriented(idx, reversed).skip(usize::from(n > 0))
                    })
                    .collect()
            })
            .collect()
    }
}

/// Merge connected line segments through degree-2 nodes.
///
/// `buf.spans` is deduplicated in place and oversized retained segments are
/// split into appended sub-spans. The witness indexes into the resulting spans.
///
/// Pass 1: build chains starting from degree != 2 endpoints (dead ends,
/// junctions) and from every protected endpoint (one any input part flags
/// as lying on the buffered clip bound), whatever its degree - a chain may
/// start or end there but never continue through it.
/// Pass 2: collect remaining unvisited segments, including pure cycles.
/// Traversal order is deterministic (sorted start points and candidate indices).
fn merge_ordered_segments(protected: &FxHashSet<IntPoint>, buf: &mut LineMergeBuffers) {
    buf.witness.clear();
    buf.chain_ends.clear();
    dedup_parallel_segments(buf);
    if buf.spans.len() < 2 {
        // A lone survivor keeps its supplied direction; graph traversal
        // could enter it from the back.
        if let Some(span) = buf.spans.first() {
            if span.len() > MAX_LINE_VERTICES {
                emit_oversized_segment(buf, 0, false);
            } else {
                buf.witness.push((0, false));
                buf.chain_ends.push(buf.witness.len());
            }
        }
        return;
    }

    let segment_count = buf.spans.len();

    // Endpoint graph: every segment end, sorted by (point, seg, is_back), so
    // each coordinate's incidences are one contiguous group. Built before
    // any oversized split, so cut points never join.
    buf.ends.clear();
    for (i, span) in buf.spans.iter().enumerate() {
        let seg = u32::try_from(i).expect("line merge segment count fits in u32");
        let range = span.range();
        for (point, is_back) in [
            (buf.coords[range.start], false),
            (buf.coords[range.end - 1], true),
        ] {
            buf.ends.push(EndRec {
                point,
                seg,
                is_back,
                protected: false,
                group_start: 0,
                group_len: 0,
            });
        }
    }
    buf.ends.sort_unstable_by(|a, b| {
        a.point
            .cmp(&b.point)
            .then(a.seg.cmp(&b.seg))
            .then(a.is_back.cmp(&b.is_back))
    });
    buf.slots.clear();
    buf.slots.resize(2 * segment_count, 0);
    let mut group = 0;
    while group < buf.ends.len() {
        let point = buf.ends[group].point;
        let mut next = group + 1;
        while next < buf.ends.len() && buf.ends[next].point == point {
            next += 1;
        }
        let is_protected = protected.contains(&point);
        let group_start = u32::try_from(group).expect("line merge end count fits in u32");
        let group_len = u32::try_from(next - group).expect("line merge degree fits in u32");
        for k in group..next {
            let end = &mut buf.ends[k];
            end.protected = is_protected;
            end.group_start = group_start;
            end.group_len = group_len;
            buf.slots[2 * end.seg as usize + usize::from(end.is_back)] =
                u32::try_from(k).expect("line merge end count fits in u32");
        }
        group = next;
    }

    buf.visited.clear();
    buf.visited.resize(segment_count, false);

    // Pass 1: chains starting from degree != 2 endpoints and from clip
    // boundary endpoints. A boundary endpoint of degree 2 must be a start
    // too: otherwise a chain passing it could only be picked up in pass 2,
    // which would lose the valid interior joins on either side of it.
    // The sorted end records are the starts in deterministic order.
    for k in 0..buf.ends.len() {
        let end = buf.ends[k];
        if end.group_len == 2 && !end.protected {
            continue;
        }
        if buf.visited[end.seg as usize] {
            continue;
        }
        build_chain(buf, end.seg as usize, end.is_back);
    }

    // Pass 2: all unvisited original segments, in index order. Pieces appended
    // while splitting oversized segments have already been emitted.
    for i in 0..segment_count {
        if buf.visited[i] {
            continue;
        }
        build_chain(buf, i, false);
    }
}

/// Remove coordinate-identical segments before endpoint graph construction.
/// A segment and its reverse describe the same line, so canonicalize on the
/// lexicographically smaller orientation. Input is sorted, so the first
/// retained direction is the least one actually supplied: indices sort by
/// canonical form with the index as tiebreak, the first of each equal run
/// survives, and survivors keep their original relative order.
fn dedup_parallel_segments(buf: &mut LineMergeBuffers) {
    let count = buf.spans.len();
    if count < 2 {
        return;
    }
    buf.canon_rev.clear();
    for idx in 0..count {
        let points = buf.points(idx);
        let reversed_is_less = points.iter().rev().cmp(points.iter()).is_lt();
        buf.canon_rev.push(reversed_is_less);
    }
    let mut order = std::mem::take(&mut buf.order);
    order.clear();
    order.extend(0..u32::try_from(count).expect("line merge segment count fits in u32"));
    let mut keep = std::mem::take(&mut buf.visited);
    keep.clear();
    keep.resize(count, false);
    let this = &*buf;
    let canonical = |idx: u32| this.oriented(idx as usize, this.canon_rev[idx as usize]);
    order.sort_unstable_by(|&a, &b| canonical(a).cmp(canonical(b)).then(a.cmp(&b)));
    for (n, &idx) in order.iter().enumerate() {
        keep[idx as usize] = n == 0 || canonical(order[n - 1]).ne(canonical(idx));
    }
    let mut kept = keep.iter();
    buf.spans
        .retain(|_| *kept.next().expect("one keep flag per segment"));
    buf.order = order;
    buf.visited = keep;
}

pub(crate) fn segment_piece_ranges(len: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    // Share one vertex with the previous piece, and stop before a start that
    // would yield only the final vertex. Short inputs yield one piece.
    (0..=len.saturating_sub(2))
        .step_by(MAX_LINE_VERTICES - 1)
        .map(move |start| start..(start + MAX_LINE_VERTICES).min(len))
}

#[cfg(any(test, debug_assertions))]
fn segment_pieces(segment: &[IntPoint]) -> impl Iterator<Item = &[IntPoint]> {
    segment_piece_ranges(segment.len()).map(move |range| &segment[range])
}

/// Emit pieces directly so the cut points never participate in endpoint joins.
/// Keep the first piece at the original index and append the rest for the witness.
/// Pieces are sub-spans of the segment's slab range, cut in its retained
/// direction.
fn emit_oversized_segment(buf: &mut LineMergeBuffers, index: usize, reversed: bool) {
    let span = buf.spans[index];
    let base = span.start as usize;
    let mut pieces = segment_piece_ranges(span.len());
    let first = pieces.next().expect("oversized segment has a first piece");
    buf.spans[index] = Span::new(base + first.start, first.len());
    let first_extra = buf.spans.len();
    buf.spans
        .extend(pieces.map(|piece| Span::new(base + piece.start, piece.len())));

    let indices = std::iter::once(index).chain(first_extra..buf.spans.len());
    let emit = |piece_index: usize| {
        buf.witness.push((piece_index, reversed));
        buf.chain_ends.push(buf.witness.len());
    };
    if reversed {
        indices.rev().for_each(emit);
    } else {
        indices.for_each(emit);
    }
}

/// Build one chain starting from `start_seg` entered at `entering_back`.
/// Walks through degree-2 nodes, respecting the vertex cap and never
/// continuing through a clip boundary point. Records the chain's
/// constituents in the witness; nothing is copied until emission.
fn build_chain(buf: &mut LineMergeBuffers, start_seg: usize, entering_back: bool) {
    if buf.spans[start_seg].len() > MAX_LINE_VERTICES {
        buf.visited[start_seg] = true;
        emit_oversized_segment(buf, start_seg, entering_back);
        return;
    }

    let chain_start = buf.witness.len();
    let mut chain_len = 0;
    let mut current_seg = start_seg;
    let mut entering_back = entering_back;

    loop {
        if buf.visited[current_seg] {
            break;
        }

        let seg_len = buf.spans[current_seg].len();

        // Count the shared vertex to preserve the existing chain breaks.
        if seg_len > MAX_LINE_VERTICES - chain_len {
            // Don't mark as visited - will be picked up as a new chain start.
            break;
        }

        buf.visited[current_seg] = true;
        buf.witness.push((current_seg, entering_back));
        chain_len += if chain_len == 0 { seg_len } else { seg_len - 1 };

        // The end we leave through: the back unless entered from the back.
        let exit_slot = buf.slots[2 * current_seg + usize::from(!entering_back)] as usize;
        let exit = buf.ends[exit_slot];

        // A clip boundary point ends the chain whatever its degree: a line
        // meeting another there was cut by the clipper, not connected.
        if exit.protected {
            break;
        }
        if exit.group_len != 2 {
            // Junction or dead end - stop chaining.
            break;
        }

        // The other incidence of the pair, not the one we arrived through.
        let group_start = exit.group_start as usize;
        let other = if exit_slot == group_start {
            group_start + 1
        } else {
            group_start
        };
        let next = buf.ends[other];

        // Both ends of the same segment at one point: a closed self-loop.
        if next.seg as usize == current_seg {
            break;
        }

        // The upfront dedup guarantees an unvisited neighbour is never a
        // duplicate of this segment, so an out-and-back continuation is
        // impossible. A visited one ends the walk on the next iteration; it
        // may be an oversized segment already cut down to its first piece.
        debug_assert!(
            buf.visited[next.seg as usize] || {
                let (a, b) = (buf.points(current_seg), buf.points(next.seg as usize));
                a != b && !a.iter().rev().eq(b.iter())
            }
        );

        current_seg = next.seg as usize;
        entering_back = next.is_back;
    }

    if chain_len >= 2 {
        buf.chain_ends.push(buf.witness.len());
    } else {
        buf.witness.truncate(chain_start);
    }
}

/// Unordered adjacent-coordinate pairs of `lines`, with multiplicity,
/// zero-length pairs ignored.
#[cfg(any(test, debug_assertions))]
fn edge_multiset(lines: &[Vec<IntPoint>]) -> std::collections::BTreeMap<[IntPoint; 2], usize> {
    let mut edges = std::collections::BTreeMap::new();
    for line in lines {
        for pair in line.windows(2) {
            if pair[0] == pair[1] {
                continue;
            }
            let edge = if pair[0] <= pair[1] {
                [pair[0], pair[1]]
            } else {
                [pair[1], pair[0]]
            };
            *edges.entry(edge).or_insert(0) += 1;
        }
    }
    edges
}

/// Reference whole-sub-line dedup, deliberately independent of
/// `dedup_parallel_segments`: a line and its reverse are one line.
#[cfg(any(test, debug_assertions))]
fn reference_dedup(input: &[Vec<IntPoint>]) -> Vec<Vec<IntPoint>> {
    let mut least_supplied = std::collections::BTreeMap::new();
    for line in input {
        let reversed: Vec<_> = line.iter().rev().copied().collect();
        let class = line.clone().min(reversed);
        let least = least_supplied.entry(class).or_insert(line);
        *least = (*least).min(line);
    }
    least_supplied.into_values().cloned().collect()
}

/// A failed witness invariant, independent of its diagnostic wording.
#[cfg(any(test, debug_assertions))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MergeViolation {
    SegmentOutOfRange { index: usize, retained: usize },
    Consumption { consumed: usize, expected: usize },
    ChainCount { chains: usize, outputs: usize },
    Disconnected { chain: usize, junction: IntPoint },
    ClipBoundary { chain: usize, junction: IntPoint },
    Reconstruction { chain: usize },
    Conservation,
}

#[cfg(any(test, debug_assertions))]
impl std::fmt::Display for MergeViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SegmentOutOfRange { index, retained } => {
                write!(f, "witness names segment {index} of {retained}")
            }
            Self::Consumption { consumed, expected } => write!(
                f,
                "chains consume {consumed} segments, independent dedup keeps {expected}"
            ),
            Self::ChainCount { chains, outputs } => {
                write!(f, "{chains} witness chains for {outputs} output lines")
            }
            Self::Disconnected { chain, junction } => write!(
                f,
                "chain {chain} joins disconnected segments at {junction:?}"
            ),
            Self::ClipBoundary { chain, junction } => write!(
                f,
                "chain {chain} continues through clip boundary point {junction:?}"
            ),
            Self::Reconstruction { chain } => {
                write!(f, "chain {chain} does not match its constituents")
            }
            Self::Conservation => f.write_str("output edges differ from the deduplicated input"),
        }
    }
}

#[cfg(any(test, debug_assertions))]
impl std::error::Error for MergeViolation {}

/// Checks what one [`merge_line_parts`] call did, from its witness:
///
/// - consumption: the chains together use every piece exactly once, matching
///   the pieces of the independently deduplicated input;
/// - reconstruction: each chain equals its constituents concatenated in the
///   recorded orientation;
/// - forbidden continuation: no join between consecutive constituents lies
///   on the clip boundary;
/// - conservation: the decoded output carries exactly the edges of the
///   deduplicated input.
///
/// Violations are described, not asserted, so tests can prove each check
/// fires on the transformation it guards against.
#[cfg(any(test, debug_assertions))]
pub(crate) fn check_merge(
    input: &[Vec<IntPoint>],
    retained: &[Vec<IntPoint>],
    merged: &[Vec<IntPoint>],
    decoded: &[Vec<IntPoint>],
    witness: &[(usize, bool)],
    chain_ends: &[usize],
    protected: &FxHashSet<IntPoint>,
) -> Result<(), MergeViolation> {
    let expected = reference_dedup(input);
    let canonical = |line: &[IntPoint]| {
        let reversed: Vec<IntPoint> = line.iter().rev().copied().collect();
        line.to_vec().min(reversed)
    };
    let mut expected_lines: Vec<_> = expected
        .iter()
        .flat_map(|line| segment_pieces(line))
        .map(canonical)
        .collect();
    let mut consumed: Vec<_> = witness
        .iter()
        .map(|&(idx, _)| {
            retained
                .get(idx)
                .map(|l| canonical(l))
                .ok_or(MergeViolation::SegmentOutOfRange {
                    index: idx,
                    retained: retained.len(),
                })
        })
        .collect::<Result<_, _>>()?;
    expected_lines.sort();
    consumed.sort();
    // Pieces of different input segments can have identical coordinates.
    let mut seen = vec![false; retained.len()];
    if consumed != expected_lines
        || witness
            .iter()
            .any(|&(idx, _)| std::mem::replace(&mut seen[idx], true))
    {
        return Err(MergeViolation::Consumption {
            consumed: consumed.len(),
            expected: expected_lines.len(),
        });
    }

    if chain_ends.len() != merged.len() {
        return Err(MergeViolation::ChainCount {
            chains: chain_ends.len(),
            outputs: merged.len(),
        });
    }
    let mut begin = 0;
    for (k, &end) in chain_ends.iter().enumerate() {
        let parts = &witness[begin..end];
        let mut rebuilt: Vec<IntPoint> = Vec::new();
        for (n, &(idx, reversed)) in parts.iter().enumerate() {
            let seg = &retained[idx];
            let oriented: Vec<IntPoint> = if reversed {
                seg.iter().rev().copied().collect()
            } else {
                seg.clone()
            };
            if n > 0 {
                let junction = oriented[0];
                if rebuilt.last() != Some(&junction) {
                    return Err(MergeViolation::Disconnected { chain: k, junction });
                }
                if protected.contains(&junction) {
                    return Err(MergeViolation::ClipBoundary { chain: k, junction });
                }
                rebuilt.extend_from_slice(&oriented[1..]);
            } else {
                rebuilt = oriented;
            }
        }
        if rebuilt != merged[k] {
            return Err(MergeViolation::Reconstruction { chain: k });
        }
        begin = end;
    }

    if edge_multiset(decoded) != edge_multiset(&expected) {
        return Err(MergeViolation::Conservation);
    }
    Ok(())
}

// Fixtures written before typed endpoints exercise the same traversal.
/// Leaves the retained segments in `segments`, as the checker reads them.
#[cfg(test)]
fn merge_line_segments(segments: &mut Vec<Vec<IntPoint>>, buf: &mut LineMergeBuffers) {
    let protected = fixture_protected(segments);
    segments.sort_unstable();
    buf.coords.clear();
    buf.spans.clear();
    for segment in segments.iter() {
        let start = buf.coords.len();
        buf.coords.extend_from_slice(segment);
        buf.spans.push(Span::new(start, segment.len()));
    }
    merge_ordered_segments(&protected, buf);
    *segments = buf.retained();
}

#[cfg(test)]
fn fixture_protected(segments: &[Vec<IntPoint>]) -> FxHashSet<IntPoint> {
    let (lo, hi) = (-128, 4224);
    segments
        .iter()
        .flat_map(|segment| [segment.first(), segment.last()])
        .flatten()
        .filter(|point| point.x == lo || point.x == hi || point.y == lo || point.y == hi)
        .copied()
        .collect()
}

#[cfg(test)]
mod violation_tests {
    use super::*;

    fn line_with_vertices(count: usize) -> Vec<IntPoint> {
        let count = i32::try_from(count).expect("test vertex count fits in i32");
        (0..count)
            .map(|i| IntPoint::new(i / 100, i % 100))
            .collect()
    }

    #[test]
    fn merge_output_is_independent_of_segment_order() {
        fn permutations(
            segments: &mut [Vec<IntPoint>],
            start: usize,
            visit: &mut impl FnMut(&[Vec<IntPoint>]),
        ) {
            if start == segments.len() {
                visit(segments);
                return;
            }
            for index in start..segments.len() {
                segments.swap(start, index);
                permutations(segments, start + 1, visit);
                segments.swap(start, index);
            }
        }

        let p = IntPoint::new;
        let mut input = [
            vec![p(10, 10), p(20, 10)],
            vec![p(20, 10), p(30, 10)],
            vec![p(20, 10), p(20, 20)],
            vec![p(30, 10), p(40, 10)],
            vec![p(20, 10), p(10, 10)],
            vec![p(50, 20), p(40, 10)],
        ];
        let mut buf = LineMergeBuffers::default();
        merge_line_segments(&mut input.to_vec(), &mut buf);
        let expected = buf.merged().clone();
        permutations(&mut input, 0, &mut |lines| {
            merge_line_segments(&mut lines.to_vec(), &mut buf);
            assert_eq!(buf.merged(), expected);
        });
    }

    #[test]
    fn reverse_class_keeps_least_direction() {
        let line = line_with_vertices(3);
        let reversed = line.iter().rev().copied().collect();
        let mut segments = vec![reversed, line.clone()];
        let mut buf = LineMergeBuffers::default();
        merge_line_segments(&mut segments, &mut buf);
        assert_eq!(buf.merged(), vec![line]);
    }

    #[test]
    fn oversized_reverse_class_uses_same_cuts_as_reference() {
        let line = line_with_vertices(6001);
        let reversed = line.iter().rev().copied().collect();
        let input = vec![reversed, line];
        let mut segments = input.clone();
        let mut buf = LineMergeBuffers::default();
        merge_line_segments(&mut segments, &mut buf);
        check_merge(
            &input,
            &segments,
            &buf.merged(),
            &buf.merged(),
            &buf.witness,
            &buf.chain_ends,
            &fixture_protected(&input),
        )
        .expect("canonical selection before splitting preserves the reference edges");
    }

    #[test]
    fn oversized_segment_is_split_after_deduplication() {
        let line = line_with_vertices(2 * MAX_LINE_VERTICES - 1);
        let reversed = line.iter().rev().copied().collect();
        let input = vec![line.clone(), reversed];
        let mut segments = input.clone();
        let mut buf = LineMergeBuffers::default();
        merge_line_segments(&mut segments, &mut buf);

        assert_eq!(
            buf.merged(),
            vec![
                line[..MAX_LINE_VERTICES].to_vec(),
                line[MAX_LINE_VERTICES - 1..].to_vec(),
            ]
        );
        check_merge(
            &input,
            &segments,
            &buf.merged(),
            &buf.merged(),
            &buf.witness,
            &buf.chain_ends,
            &fixture_protected(&input),
        )
        .expect("split preserves the deduplicated line");
    }

    #[test]
    fn reversed_oversized_segment_preserves_joins_at_its_cut() {
        let line = line_with_vertices(MAX_LINE_VERTICES + 3);
        let a = IntPoint::new(100, 0);
        let b = IntPoint::new(100, 1);
        let input = vec![
            line.iter().rev().copied().collect(),
            vec![a, line[3]],
            vec![line[3], b],
        ];
        let mut segments = input.clone();
        let mut buf = LineMergeBuffers::default();
        merge_line_segments(&mut segments, &mut buf);

        assert_eq!(
            buf.merged(),
            vec![line[..4].to_vec(), line[3..].to_vec(), vec![a, line[3], b]]
        );
        check_merge(
            &input,
            &segments,
            &buf.merged(),
            &buf.merged(),
            &buf.witness,
            &buf.chain_ends,
            &fixture_protected(&input),
        )
        .expect("split preserves edges and traversal direction");
    }

    #[test]
    fn chain_cap_still_charges_the_shared_vertex() {
        let line = line_with_vertices(MAX_LINE_VERTICES);
        let join = MAX_LINE_VERTICES - 2;
        let mut segments = vec![line[..=join].to_vec(), line[join..].to_vec()];
        let mut buf = LineMergeBuffers::default();
        merge_line_segments(&mut segments, &mut buf);

        assert_eq!(
            buf.merged(),
            vec![line[..=join].to_vec(), vec![line[join + 1], line[join]]]
        );
    }

    #[test]
    fn protection_from_a_reverse_duplicate_survives_dedup() {
        // The join is at an ordinary coordinate. Its carried flag, on
        // the duplicate that sorts last, is the only reason to stop.
        let mut input = TileGeomBuf::default();
        assert!(input.push_line([(10, 10), (20, 10)], LineEnds::default()));
        assert!(input.push_line([(20, 10), (30, 10)], LineEnds::default()));
        assert!(input.push_line(
            [(20, 10), (10, 10)],
            LineEnds {
                start_on_bound: true,
                end_on_bound: false,
            }
        ));
        let parts: Vec<_> = input
            .view()
            .parts()
            .map(|(part, points)| LinePart {
                points,
                ends: part.ends(),
            })
            .collect();
        let mut output = TileGeomBuf::default();
        merge_line_parts(&parts, &mut LineMergeBuffers::default(), &mut output);
        let paths: Vec<Vec<_>> = output
            .view()
            .parts()
            .map(|(_, points)| points.iter().collect())
            .collect();
        assert_eq!(paths, [vec![(10, 10), (20, 10)], vec![(20, 10), (30, 10)]]);
    }

    #[test]
    fn checker_reports_each_witness_violation() {
        let a = IntPoint::new(0, 0);
        let b = IntPoint::new(10, 0);
        let c = IntPoint::new(20, 0);
        let input = vec![vec![a, b], vec![b, c]];
        let merged = vec![vec![a, b, c]];
        let witness = [(0, false), (1, false)];
        let check = |output: &[Vec<IntPoint>],
                     decoded: &[Vec<IntPoint>],
                     parts: &[(usize, bool)],
                     ends: &[usize]| {
            check_merge(
                &input,
                &input,
                output,
                decoded,
                parts,
                ends,
                &fixture_protected(&input),
            )
        };
        assert!(matches!(
            check(&merged, &merged, &[(2, false)], &[1]),
            Err(MergeViolation::SegmentOutOfRange {
                index: 2,
                retained: 2
            })
        ));
        assert!(matches!(
            check(&merged, &merged, &[(0, false)], &[1]),
            Err(MergeViolation::Consumption {
                consumed: 1,
                expected: 2
            })
        ));
        assert!(matches!(
            check(&merged, &merged, &witness, &[]),
            Err(MergeViolation::ChainCount {
                chains: 0,
                outputs: 1
            })
        ));
        assert!(matches!(
            check(&merged, &merged, &[(0, false), (1, true)], &[2]),
            Err(MergeViolation::Disconnected { chain: 0, .. })
        ));
        assert!(matches!(
            check(&input, &merged, &witness, &[2, 2]),
            Err(MergeViolation::Reconstruction { chain: 0 })
        ));
        assert_eq!(
            check(&merged, &input[..1], &witness, &[2]),
            Err(MergeViolation::Conservation)
        );
    }
    fn lines(raw: &[&[(i32, i32)]]) -> Vec<Vec<(i32, i32)>> {
        raw.iter().map(|line| line.to_vec()).collect()
    }

    fn into_coordinates(lines: Vec<Vec<IntPoint>>) -> Vec<Vec<(i32, i32)>> {
        lines
            .into_iter()
            .map(|line| line.into_iter().map(|point| (point.x, point.y)).collect())
            .collect()
    }

    fn into_points(lines: &[Vec<(i32, i32)>]) -> Vec<Vec<IntPoint>> {
        lines
            .iter()
            .map(|line| line.iter().copied().map(IntPoint::from).collect())
            .collect()
    }

    /// Check a fabricated chain using the same coordinates as its decoded output.
    fn check_raw_merge(
        input: &[Vec<(i32, i32)>],
        retained: &[Vec<(i32, i32)>],
        merged: &[Vec<(i32, i32)>],
        witness: &[(usize, bool)],
        chain_ends: &[usize],
    ) -> Result<(), MergeViolation> {
        let merged = into_points(merged);
        check_merge(
            &into_points(input),
            &into_points(retained),
            &merged,
            &merged,
            witness,
            chain_ends,
            &fixture_protected(&into_points(input)),
        )
    }

    fn run_merge(input: &[Vec<IntPoint>]) -> (Vec<Vec<IntPoint>>, LineMergeBuffers) {
        let mut retained = input.to_vec();
        let mut buffers = LineMergeBuffers::default();
        merge_line_segments(&mut retained, &mut buffers);
        (retained, buffers)
    }

    /// Runs the real merger on raw pieces and asserts the invariant checker
    /// accepts what it did. Returns the merged chains.
    fn merge_checked(input: &[Vec<(i32, i32)>]) -> Vec<Vec<(i32, i32)>> {
        let input = into_points(input);
        let (retained, buffers) = run_merge(&input);
        check_merge(
            &input,
            &retained,
            &buffers.merged(),
            &buffers.merged(),
            &buffers.witness,
            &buffers.chain_ends,
            &fixture_protected(&input),
        )
        .expect("merger output passes its own checker");
        into_coordinates(buffers.merged())
    }

    /// Norway z13/4319/2421, boundaries: two distinct admin-4 ways, decoded from
    /// the pre-assembly sort records. Neither retraces; both leave the tile
    /// through the same quantized point (1565,4224).
    fn norway_z13_pair() -> Vec<Vec<(i32, i32)>> {
        lines(&[
            &[
                (1565, 4224),
                (1652, 4051),
                (2304, 3749),
                (2423, 3777),
                (2506, 3941),
                (2793, 4224),
            ],
            &[
                (1565, 4224),
                (1652, 4051),
                (2336, 3745),
                (2423, 3777),
                (2506, 3941),
                (2787, 4224),
            ],
        ])
    }

    /// Norway z12/2159/1211: the same two ways, meeting at (3275,-128).
    fn norway_z12_pair() -> Vec<Vec<(i32, i32)>> {
        lines(&[
            &[(3275, -128), (3301, -77), (3551, 170)],
            &[(3275, -128), (3301, -77), (3625, 248)],
        ])
    }

    #[test]
    fn norway_pairs_stay_separate_through_the_clip_boundary() {
        for input in [norway_z13_pair(), norway_z12_pair()] {
            let merged = merge_checked(&input);
            assert_eq!(
                merged.len(),
                2,
                "two clipped pieces must not be spliced: {merged:?}"
            );
            assert!(merged.iter().all(|line| !line.iter().eq(line.iter().rev())));
            let mut got = merged.clone();
            let mut want = input.clone();
            got.sort();
            want.sort();
            assert_eq!(got, want, "pieces pass through unchanged");
        }
    }

    #[test]
    fn checker_rejects_a_splice_through_the_clip_boundary() {
        // What the merger did before the fix: enter piece 0 reversed from its far
        // end, arrive at (1565,4224), continue into piece 1. Every edge is
        // conserved, so only the forbidden-continuation check can see it.
        let input = norway_z13_pair();
        let mut spliced: Vec<(i32, i32)> = input[0].iter().rev().copied().collect();
        spliced.extend_from_slice(&input[1][1..]);
        let witness = [(0, true), (1, false)];
        let violation = check_raw_merge(&input, &input, &[spliced], &witness, &[2])
            .expect_err("a join through the clip boundary must be rejected");
        assert!(matches!(violation, MergeViolation::ClipBoundary { .. }));
    }

    #[test]
    fn checker_rejects_out_and_back_chains_from_duplicate_segments() {
        // The historical merger kept duplicate pieces and walked them into an
        // out-and-back. Pass-1 route: J=(0,0) is a junction, E=(10,0) degree 2.
        let input = lines(&[&[(0, 0), (10, 0)], &[(0, 0), (10, 0)], &[(0, 0), (0, 10)]]);
        let palindrome = vec![(0, 0), (10, 0), (0, 0)];
        let old = [palindrome.clone(), vec![(0, 0), (0, 10)]];
        let violation = check_raw_merge(
            &input,
            &input,
            &old,
            &[(0, false), (1, true), (2, false)],
            &[2, 3],
        )
        .expect_err("the fabricated spike must be rejected");
        assert!(matches!(violation, MergeViolation::Consumption { .. }));

        // Pass-2 route: an isolated duplicate pair, both endpoints degree 2.
        let input = lines(&[&[(0, 0), (10, 0)], &[(0, 0), (10, 0)]]);
        check_raw_merge(
            &input,
            &input,
            &[palindrome],
            &[(0, false), (1, true)],
            &[2],
        )
        .expect_err("the pass-2 fabricated spike must be rejected");
    }

    #[test]
    fn checker_rejects_a_chain_with_a_missing_edge() {
        // The real witness describes a complete chain, so a shortened chain
        // should fail witness reconstruction.
        let input = into_points(&lines(&[&[(0, 0), (10, 0)], &[(10, 0), (20, 0)]]));
        let (retained, buffers) = run_merge(&input);
        check_merge(
            &input,
            &retained,
            &buffers.merged(),
            &buffers.merged(),
            &buffers.witness,
            &buffers.chain_ends,
            &fixture_protected(&input),
        )
        .expect("real merge is valid");
        let truncated = vec![vec![IntPoint::new(0, 0), IntPoint::new(10, 0)]];
        let result = check_merge(
            &input,
            &retained,
            &truncated,
            &truncated,
            &buffers.witness,
            &buffers.chain_ends,
            &fixture_protected(&input),
        );
        assert!(matches!(result, Err(MergeViolation::Reconstruction { .. })));
    }

    #[test]
    fn interior_touch_of_the_clip_boundary_is_not_a_splice() {
        // L1 touches the boundary at an interior vertex P while L2 ends there:
        // a coordinate coincidence, not a join. Nothing merges and nothing fires.
        let p = (2000, 4224);
        let input = lines(&[&[(1900, 4100), p, (2100, 4100)], &[p, (2000, 4000)]]);
        let merged = merge_checked(&input);
        assert_eq!(merged.len(), 2, "{merged:?}");
    }

    #[test]
    fn interior_join_between_boundary_pieces_survives() {
        // B->A and B->C with A and C on the boundary: B is an ordinary degree-2
        // interior join and must still merge, into one chain from A to C.
        let a = (-128, 500);
        let b = (300, 520);
        let c = (4224, 600);
        let input = lines(&[&[b, a], &[b, c]]);
        let merged = merge_checked(&input);
        assert_eq!(merged.len(), 1, "{merged:?}");
        assert_eq!(merged[0], vec![a, b, c]);
    }

    #[test]
    fn boundary_endpoint_of_degree_two_still_starts_a_chain() {
        // A chain A-B-C whose end C is shared with a second chain C-D-E, C on
        // the boundary: both chains must come out whole, split only at C.
        let c = (4224, 800);
        let input = lines(&[
            &[(100, 100), (200, 200)],
            &[(200, 200), c],
            &[c, (300, 900)],
            &[(300, 900), (100, 1000)],
        ]);
        let merged = merge_checked(&input);
        assert_eq!(merged.len(), 2, "{merged:?}");
        // Chain orientation follows the sorted start points; compare undirected.
        let has = |want: &[(i32, i32)]| {
            let reversed: Vec<(i32, i32)> = want.iter().rev().copied().collect();
            merged.iter().any(|line| line == want || *line == reversed)
        };
        assert!(has(&[(100, 100), (200, 200), c]), "{merged:?}");
        assert!(has(&[c, (300, 900), (100, 1000)]), "{merged:?}");
    }
}
