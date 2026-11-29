use super::{BaseLine, IntPoint};

/// Per-vertex retention levels of one source line, shared by every
/// tolerance of a level list.
#[derive(Default)]
pub(crate) struct DpScratch {
    /// The lowest level index that keeps each vertex, `NEVER` for none.
    level: Vec<u8>,
    stack: Vec<(usize, usize, u8)>,
}

const NEVER: u8 = u8::MAX;

/// One level per zoom at most.
const MAX_LEVELS: usize = 16;

fn offset(p: IntPoint, a: IntPoint) -> (i128, i128) {
    (
        i128::from(p.x) - i128::from(a.x),
        i128::from(p.y) - i128::from(a.y),
    )
}

fn squared((x, y): (i128, i128)) -> u128 {
    (x * x + y * y).unsigned_abs()
}

/// Exact integer Douglas-Peucker in base space at one tolerance. Every
/// vertex farther than `tol` (segment distance, strict) from its span is
/// split on, first in span on ties. Open lines keep both ends; pins
/// partition the spans. A closed line runs the two-sweep anchor search from
/// its least `(y, x, pinned)` rotation (the anchor sweeps settle ties on the
/// last vertex in rotation order), so the kept set is independent of the
/// stored start, and the output is re-closed in source order.
#[cfg(test)]
pub(crate) fn simplify(line: &BaseLine, tol: i64, out: &mut BaseLine, scratch: &mut DpScratch) {
    build_levels(line, &[tol], scratch);
    extract(line, 0, out, scratch);
}

/// Runs the Douglas-Peucker subdivision of `line` once for every tolerance
/// in `tols`, which must be positive and non-increasing. Extracting level `k` afterwards
/// yields exactly what a separate run at `tols[k]` keeps.
///
/// That holds because nothing in the subdivision depends on the tolerance
/// except where it stops: source, pins and closed-line anchors are fixed,
/// and the split chosen for a span is the exact farthest vertex (first in
/// span on ties) whatever the threshold, which only decides whether that
/// split happens. A vertex therefore survives a tolerance exactly when every
/// split on its ancestor path exceeds it, so its level is the largest of
/// the first levels each ancestor split passes. The tree is built down to
/// the last (finest) tolerance only.
pub(crate) fn build_levels(line: &BaseLine, tols: &[i64], scratch: &mut DpScratch) {
    let level = &mut scratch.level;
    level.clear();
    // Positive and non-increasing, so the squares are non-increasing too.
    debug_assert!(tols.iter().all(|&t| t > 0) && tols.windows(2).all(|w| w[0] >= w[1]));
    assert!(tols.len() <= MAX_LEVELS, "at most one level per zoom");
    if tols.is_empty() || line.points.len() < 2 {
        return;
    }
    let end = line.points.len() - 1;
    level.extend(line.pins.iter().map(|&pin| if pin { 0 } else { NEVER }));

    let (start, span_end, cycle) = if line.closed {
        let canonical = line.cycle_start(end);
        let farthest = |source| {
            (0..end)
                .map(|i| (canonical + i) % end)
                .max_by_key(|&i| squared(offset(line.points[i], line.points[source])))
                .expect("nonconstant cycle")
        };
        let a = farthest(canonical);
        let b = farthest(a);
        level[b] = 0;
        (a, a + end, end)
    } else {
        (0, end, 0)
    };
    let index = |i| {
        if cycle != 0 && i >= cycle {
            i - cycle
        } else {
            i
        }
    };
    level[start] = 0;
    level[index(span_end)] = 0;

    let mut squares = [0; MAX_LEVELS];
    for (square, &t) in squares.iter_mut().zip(tols) {
        *square = (i128::from(t) * i128::from(t)).unsigned_abs();
    }
    let squares = &squares[..tols.len()];
    let tol_sq = squares[tols.len() - 1];
    let mut left = start;
    for right in start + 1..=span_end {
        if level[index(right)] != 0 {
            continue;
        }
        if right > left + 1 {
            scratch.stack.push((left, right, 0));
        }
        while let Some((lo, hi, parent)) = scratch.stack.pop() {
            if let Some((split, distance)) =
                farthest_over(lo, hi, tol_sq, |i| line.points[index(i)])
            {
                // The finest tolerance passed, so some level at or past the
                // parent's does.
                let first = (usize::from(parent)..squares.len())
                    .find(|&k| distance.exceeds(squares[k]))
                    .expect("the finest tolerance passed");
                let own = u8::try_from(first).expect("fewer levels than NEVER");
                level[index(split)] = own;
                if hi > split + 1 {
                    scratch.stack.push((split, hi, own));
                }
                if split > lo + 1 {
                    scratch.stack.push((lo, split, own));
                }
            }
        }
        left = right;
    }
}

/// The line `build_levels` keeps at level `k`, compacted into `out`.
pub(crate) fn extract(line: &BaseLine, k: u8, out: &mut BaseLine, scratch: &DpScratch) {
    out.points.clear();
    out.pins.clear();
    out.closed = line.closed;
    if scratch.level.is_empty() {
        return;
    }
    let unique_len = if line.closed {
        line.points.len() - 1
    } else {
        line.points.len()
    };
    for (i, &level) in scratch.level[..unique_len].iter().enumerate() {
        if level <= k {
            out.push(line.points[i], line.pins[i]);
        }
    }
    if line.closed {
        out.close_cycle();
    }
}

/// The exact distance of a split vertex from its span, as `farthest_over`
/// compared it.
#[derive(Clone, Copy)]
enum Distance {
    /// Squared distance to the nearer span endpoint.
    Endpoint(u128),
    /// Squared cross product over the squared span length.
    Interior { cross_sq: u128, len_sq: u128 },
}

impl Distance {
    fn exceeds(self, tol_sq: u128) -> bool {
        match self {
            Self::Endpoint(distance) => distance > tol_sq,
            Self::Interior { cross_sq, len_sq } => cross_sq > tol_sq * len_sq,
        }
    }
}

// All points are within the overlay interval. Offsets are below 2^31
// in magnitude, so the squared determinant fits u128.
fn farthest_over(
    lo: usize,
    hi: usize,
    tol_sq: u128,
    point: impl Fn(usize) -> IntPoint,
) -> Option<(usize, Distance)> {
    let a = point(lo);
    let b = point(hi);
    let (dx, dy) = offset(b, a);
    let len_sq = dx * dx + dy * dy;
    let mut endpoint = (tol_sq, lo);
    let mut interior = (0, lo);
    for i in lo + 1..hi {
        let p = point(i);
        let (x, y) = offset(p, a);
        let dot = dx * x + dy * y;
        if dot <= 0 || dot >= len_sq {
            let distance = if dot <= 0 {
                squared((x, y))
            } else {
                squared(offset(p, b))
            };
            if distance > endpoint.0 {
                endpoint = (distance, i);
            }
        } else {
            let cross = (dx * y - dy * x).unsigned_abs();
            if cross > interior.0 {
                interior = (cross, i);
            }
        }
    }

    let len_sq = len_sq.unsigned_abs();
    let cross_sq = interior.0 * interior.0;
    if cross_sq > tol_sq * len_sq {
        // Defer division until there is an endpoint contender. Comparing
        // quotients avoids cross multiplication with a squared determinant.
        let split = Some((interior.1, Distance::Interior { cross_sq, len_sq }));
        if endpoint.1 == lo {
            return split;
        }
        let quotient = cross_sq / len_sq;
        if quotient > endpoint.0
            || (quotient == endpoint.0 && (cross_sq % len_sq != 0 || interior.1 < endpoint.1))
        {
            return split;
        }
    }
    (endpoint.1 != lo).then_some((endpoint.1, Distance::Endpoint(endpoint.0)))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::geometry::line) fn reference_distance(
        p: IntPoint,
        a: IntPoint,
        b: IntPoint,
    ) -> (u128, u128) {
        let (x, y) = offset(p, a);
        let (dx, dy) = offset(b, a);
        let length = dx * dx + dy * dy;
        let projection = (x * dx + y * dy).clamp(0, length);
        if projection == 0 {
            (squared((x, y)), 1)
        } else if projection == length {
            (squared(offset(p, b)), 1)
        } else {
            // Subtract the squared parallel component from the squared norm.
            let length = length.unsigned_abs();
            (
                squared((x, y)) * length - projection.unsigned_abs().pow(2),
                length,
            )
        }
    }

    // Compare positive fractions by successive Euclidean quotients. This
    // stays exact even when the cross products exceed u128.
    fn compare((mut a, mut b): (u128, u128), (mut c, mut d): (u128, u128)) -> std::cmp::Ordering {
        let mut reverse = false;
        loop {
            let order = (a / b).cmp(&(c / d));
            let (left, right) = (a % b, c % d);
            if !order.is_eq() || left == 0 || right == 0 {
                let order = order.then_with(|| left.cmp(&right));
                return if reverse { order.reverse() } else { order };
            }
            (a, b, c, d) = (b, left, d, right);
            reverse = !reverse;
        }
    }

    #[test]
    fn interior_and_endpoint_winners_compare_exactly() {
        let [a, end, interior, b] =
            [(0, 0), (-3, 4), (2, 5), (4, 0)].map(|(x, y)| IntPoint::new(x, y));
        for points in [[a, end, interior, b], [a, interior, end, b]] {
            assert_eq!(
                farthest_over(0, 3, 0, |i| points[i]).map(|(i, _)| i),
                Some(1)
            );
        }

        // The interior distance squared is 49/10, just above the endpoint's 4.
        let points = [(0, 0), (-2, 0), (2, 3), (3, 1)].map(|(x, y)| IntPoint::new(x, y));
        assert_eq!(
            farthest_over(0, 3, 4, |i| points[i]).map(|(i, _)| i),
            Some(2)
        );
    }

    #[test]
    fn dp_exact_matches_rational_reference() {
        let mut state = 0x26d3_81b9_u32;
        let mut coordinate = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            i32::try_from(state >> 1).expect("31 bits") - (1 << 30)
        };
        for case in 0..1000 {
            let mut points: Vec<_> = (0..12)
                .map(|_| IntPoint::new(coordinate(), coordinate()))
                .collect();
            if case % 10 == 0 {
                points[11] = points[0];
            }
            let tolerance = (1u128 << (case % 19)).pow(2);
            let mut winner = None;
            let mut distance = (tolerance, 1);
            for i in 1..11 {
                let candidate = reference_distance(points[i], points[0], points[11]);
                if compare(candidate, distance).is_gt() {
                    distance = candidate;
                    winner = Some(i);
                }
            }
            assert_eq!(
                farthest_over(0, 11, tolerance, |i| points[i]).map(|(i, _)| i),
                winner
            );
        }
    }
}
