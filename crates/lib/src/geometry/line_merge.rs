use rustc_hash::{FxHashMap, FxHashSet};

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
    let mut segments = std::mem::take(&mut buf.segments);
    segments.clear();
    for part in ordered {
        let to_point = |(x, y)| IntPoint::new(x, y);
        if part.ends.start_on_bound {
            protected.insert(to_point(part.points.get(0)));
        }
        if part.ends.end_on_bound {
            protected.insert(to_point(part.points.get(part.points.len() - 1)));
        }
        segments.push(part.points.iter().map(to_point).collect());
    }
    #[cfg(debug_assertions)]
    let input = segments.clone();
    merge_ordered_segments(&mut segments, &protected, buf);
    out.clear();
    for line in &buf.merged {
        let ends = LineEnds {
            start_on_bound: protected.contains(&line[0]),
            end_on_bound: protected.contains(&line[line.len() - 1]),
        };
        out.push_line(line.iter().map(|point| (point.x, point.y)), ends);
    }
    #[cfg(debug_assertions)]
    {
        let decoded: Vec<_> = out
            .view()
            .parts()
            .map(|(_, points)| points.iter().map(|(x, y)| IntPoint::new(x, y)).collect())
            .collect();
        if let Err(violation) = check_merge(
            &input,
            &segments,
            &buf.merged,
            &decoded,
            &buf.witness,
            &buf.chain_ends,
            &protected,
        ) {
            panic!("line merge invariant violated: {violation}");
        }
    }
    buf.segments = segments;
    buf.protected = protected;
}

/// Which end of a segment participates at an endpoint.
#[derive(Clone, Copy)]
struct SegEnd {
    seg_idx: usize,
    is_back: bool,
}

/// Working buffers and output of [`merge_line_parts`].
///
/// `witness` records, for every output chain in order, the retained segments
/// it concatenates as `(segment index, traversed reversed)`; `chain_ends[k]`
/// is the exclusive end of chain `k` in `witness`. It is what lets the
/// invariant checker see which joins the merger made, rather than inferring
/// them from output shape, which cannot tell a join from a coincidence.
#[derive(Default)]
pub(crate) struct LineMergeBuffers {
    pub(crate) merged: Vec<Vec<IntPoint>>,
    pub(crate) witness: Vec<(usize, bool)>,
    pub(crate) chain_ends: Vec<usize>,
    visited: Vec<bool>,
    starts: Vec<(i32, i32, usize, bool)>,
    chain: Vec<IntPoint>,
    segments: Vec<Vec<IntPoint>>,
    protected: FxHashSet<IntPoint>,
}

/// Merge connected line segments through degree-2 nodes.
///
/// `segments` is deduplicated in place and oversized retained segments are
/// split. The witness indexes into the resulting segments.
///
/// Pass 1: build chains starting from degree != 2 endpoints (dead ends,
/// junctions) and from every protected endpoint (one any input part flags
/// as lying on the buffered clip bound), whatever its degree - a chain may
/// start or end there but never continue through it.
/// Pass 2: collect remaining unvisited segments, including pure cycles.
/// Traversal order is deterministic (sorted start points and candidate indices).
fn merge_ordered_segments(
    segments: &mut Vec<Vec<IntPoint>>,
    protected: &FxHashSet<IntPoint>,
    buf: &mut LineMergeBuffers,
) {
    buf.merged.clear();
    buf.witness.clear();
    buf.chain_ends.clear();
    dedup_parallel_segments(segments);
    if segments.len() < 2 {
        if let Some(segment) = segments.first() {
            if segment.len() > MAX_LINE_VERTICES {
                emit_oversized_segment(segments, buf, 0, false);
            } else {
                buf.merged.push(segment.clone());
                buf.witness.push((0, false));
                buf.chain_ends.push(buf.witness.len());
            }
        }
        return;
    }

    let segment_count = segments.len();

    // Build endpoint graph
    let mut endpoints: FxHashMap<IntPoint, Vec<SegEnd>> = FxHashMap::default();
    for (i, seg) in segments.iter().enumerate() {
        let front = seg[0];
        let back = seg[seg.len() - 1];
        endpoints.entry(front).or_default().push(SegEnd {
            seg_idx: i,
            is_back: false,
        });
        endpoints.entry(back).or_default().push(SegEnd {
            seg_idx: i,
            is_back: true,
        });
    }

    buf.visited.clear();
    buf.visited.resize(segment_count, false);

    // Pass 1: chains starting from degree != 2 endpoints and from clip
    // boundary endpoints. A boundary endpoint of degree 2 must be a start
    // too: otherwise a chain passing it could only be picked up in pass 2,
    // which would lose the valid interior joins on either side of it.
    // Sort starts for deterministic output.
    buf.starts.clear();
    for (&point, ends) in &endpoints {
        if ends.len() != 2 || protected.contains(&point) {
            for &se in ends {
                buf.starts.push((point.x, point.y, se.seg_idx, se.is_back));
            }
        }
    }
    buf.starts.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
    });

    let starts = std::mem::take(&mut buf.starts);
    for &(_, _, seg_idx, is_back) in &starts {
        if buf.visited[seg_idx] {
            continue;
        }
        build_chain(segments, &endpoints, protected, buf, seg_idx, is_back);
    }
    buf.starts = starts;

    // Pass 2: all unvisited original segments, in index order. Pieces appended
    // while splitting oversized segments have already been emitted.
    for i in 0..segment_count {
        if buf.visited[i] {
            continue;
        }
        build_chain(segments, &endpoints, protected, buf, i, false);
    }
}

/// Remove coordinate-identical segments before endpoint graph construction.
/// A segment and its reverse describe the same line, so canonicalize on the
/// lexicographically smaller orientation. Input is sorted, so the first
/// retained direction is the least one actually supplied.
fn dedup_parallel_segments(segments: &mut Vec<Vec<IntPoint>>) {
    let mut seen: FxHashSet<Vec<IntPoint>> = FxHashSet::default();
    segments.retain(|segment| {
        let mut reversed = segment.clone();
        reversed.reverse();
        let key = if segment <= &reversed {
            segment.clone()
        } else {
            reversed
        };
        seen.insert(key)
    });
}

pub(crate) fn segment_piece_ranges(len: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    // Share one vertex with the previous piece, and stop before a start that
    // would yield only the final vertex. Short inputs yield one piece.
    (0..=len.saturating_sub(2))
        .step_by(MAX_LINE_VERTICES - 1)
        .map(move |start| start..(start + MAX_LINE_VERTICES).min(len))
}

fn segment_pieces(segment: &[IntPoint]) -> impl Iterator<Item = &[IntPoint]> {
    segment_piece_ranges(segment.len()).map(move |range| &segment[range])
}

/// Emit pieces directly so the cut points never participate in endpoint joins.
/// Keep the first piece at the original index and append the rest for the witness.
fn emit_oversized_segment(
    segments: &mut Vec<Vec<IntPoint>>,
    buf: &mut LineMergeBuffers,
    index: usize,
    reversed: bool,
) {
    let segment = std::mem::take(&mut segments[index]);
    let mut pieces = segment_pieces(&segment);
    segments[index] = pieces
        .next()
        .expect("oversized segment has a first piece")
        .to_vec();
    let first_extra = segments.len();
    segments.extend(pieces.map(<[IntPoint]>::to_vec));

    let indices = std::iter::once(index).chain(first_extra..segments.len());
    let emit = |piece_index: usize| {
        let mut piece = segments[piece_index].clone();
        if reversed {
            piece.reverse();
        }
        buf.merged.push(piece);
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
/// continuing through a clip boundary point. Emits the chain into
/// `buf.merged` and its constituents into the witness.
fn build_chain(
    segments: &mut Vec<Vec<IntPoint>>,
    endpoints: &FxHashMap<IntPoint, Vec<SegEnd>>,
    protected: &FxHashSet<IntPoint>,
    buf: &mut LineMergeBuffers,
    start_seg: usize,
    entering_back: bool,
) {
    if segments[start_seg].len() > MAX_LINE_VERTICES {
        buf.visited[start_seg] = true;
        emit_oversized_segment(segments, buf, start_seg, entering_back);
        return;
    }

    let chain = &mut buf.chain;
    let visited = &mut buf.visited;
    chain.clear();
    let chain_start = buf.witness.len();
    let mut current_seg = start_seg;
    let mut entering_back = entering_back;

    loop {
        if visited[current_seg] {
            break;
        }

        let seg = &segments[current_seg];

        // Count the shared vertex to preserve the existing chain breaks.
        if seg.len() > MAX_LINE_VERTICES - chain.len() {
            // Don't mark as visited - will be picked up as a new chain start.
            break;
        }

        visited[current_seg] = true;
        buf.witness.push((current_seg, entering_back));

        // Append segment points (possibly reversed).
        if entering_back {
            if chain.is_empty() {
                chain.extend(seg.iter().rev());
            } else {
                chain.extend(seg.iter().rev().skip(1));
            }
        } else if chain.is_empty() {
            chain.extend_from_slice(seg);
        } else {
            chain.extend_from_slice(&seg[1..]);
        }

        // Find exit point.
        let exit_point = if entering_back {
            seg[0]
        } else {
            seg[seg.len() - 1]
        };

        // A clip boundary point ends the chain whatever its degree: a line
        // meeting another there was cut by the clipper, not connected.
        if protected.contains(&exit_point) {
            break;
        }

        // Look for next segment at exit point.
        let Some(ends) = endpoints.get(&exit_point) else {
            break;
        };
        if ends.len() != 2 {
            // Junction or dead end - stop chaining.
            break;
        }

        // Find the other SegEnd (not the one we arrived through).
        // Our exit SegEnd: (current_seg, is_back = !entering_back).
        let our_exit_is_back = !entering_back;
        let other = ends
            .iter()
            .find(|e| !(e.seg_idx == current_seg && e.is_back == our_exit_is_back));
        let Some(&next) = other else {
            // Self-loop: both ends of same segment at same point.
            break;
        };

        // If the "other" is still the same segment (both ends at same point,
        // but different is_back), it's a closed self-loop - stop.
        if next.seg_idx == current_seg {
            break;
        }

        // The upfront dedup makes this unreachable for current inputs, but keep
        // the traversal guard so a future multi-pass merger cannot append a
        // duplicate segment as an out-and-back continuation.
        if segments[next.seg_idx] == *seg || segments[next.seg_idx].iter().rev().eq(seg.iter()) {
            break;
        }

        current_seg = next.seg_idx;
        entering_back = next.is_back;
    }

    if chain.len() >= 2 {
        buf.merged.push(std::mem::take(chain));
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
#[cfg(test)]
fn merge_line_segments(segments: &mut Vec<Vec<IntPoint>>, buf: &mut LineMergeBuffers) {
    let protected = fixture_protected(segments);
    segments.sort_unstable();
    merge_ordered_segments(segments, &protected, buf);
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
        let expected = buf.merged.clone();
        permutations(&mut input, 0, &mut |lines| {
            merge_line_segments(&mut lines.to_vec(), &mut buf);
            assert_eq!(buf.merged, expected);
        });
    }

    #[test]
    fn reverse_class_keeps_least_direction() {
        let line = line_with_vertices(3);
        let reversed = line.iter().rev().copied().collect();
        let mut segments = vec![reversed, line.clone()];
        let mut buf = LineMergeBuffers::default();
        merge_line_segments(&mut segments, &mut buf);
        assert_eq!(buf.merged, vec![line]);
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
            &buf.merged,
            &buf.merged,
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
            buf.merged,
            vec![
                line[..MAX_LINE_VERTICES].to_vec(),
                line[MAX_LINE_VERTICES - 1..].to_vec(),
            ]
        );
        check_merge(
            &input,
            &segments,
            &buf.merged,
            &buf.merged,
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
            buf.merged,
            vec![line[..4].to_vec(), line[3..].to_vec(), vec![a, line[3], b]]
        );
        check_merge(
            &input,
            &segments,
            &buf.merged,
            &buf.merged,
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
            buf.merged,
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
            &buffers.merged,
            &buffers.merged,
            &buffers.witness,
            &buffers.chain_ends,
            &fixture_protected(&input),
        )
        .expect("merger output passes its own checker");
        into_coordinates(buffers.merged)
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
            &buffers.merged,
            &buffers.merged,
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
