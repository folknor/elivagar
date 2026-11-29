use std::cmp::Ordering;

use super::{BaseRect, IntPoint};
use crate::geometry::poly::space::{Axis, crossing_point};

#[derive(Clone, Copy)]
struct Cut {
    num: i64,
    den: i64,
    axis: Axis,
    bound: i32,
}

impl Cut {
    fn cmp(self, other: Self) -> Ordering {
        (i128::from(self.num) * i128::from(other.den))
            .cmp(&(i128::from(other.num) * i128::from(self.den)))
    }

    fn point(self, a: IntPoint, b: IntPoint) -> IntPoint {
        crossing_point(a, b, self.axis, self.bound)
    }
}

fn segment(a: IntPoint, b: IntPoint, rect: BaseRect) -> Option<(Cut, Cut)> {
    let mut entry = Cut {
        num: 0,
        den: 1,
        axis: Axis::X,
        bound: 0,
    };
    let mut exit = Cut { num: 1, ..entry };
    for (axis, a, b, lo, hi) in [
        (Axis::X, a.x, b.x, rect.min_x(), rect.max_x()),
        (Axis::Y, a.y, b.y, rect.min_y(), rect.max_y()),
    ] {
        if (a < lo && b < lo) || (a > hi && b > hi) {
            return None;
        }
        let den = (i64::from(b) - i64::from(a)).abs();
        let cut = |p, bound| Cut {
            num: (i64::from(p) - i64::from(bound)).abs(),
            den,
            axis,
            bound,
        };
        if a < lo || a > hi {
            let candidate = cut(a, if a < lo { lo } else { hi });
            if candidate.cmp(entry).is_gt() {
                entry = candidate;
            }
        }
        if b < lo || b > hi {
            let candidate = cut(a, if b < lo { lo } else { hi });
            if candidate.cmp(exit).is_lt() {
                exit = candidate;
            }
        }
    }
    entry.cmp(exit).is_lt().then_some((entry, exit))
}

/// Liang-Barsky against the closed `rect` with exact rational parameters.
/// Crossings come from the original segment endpoints through the shared
/// `crossing_point`. Continuity follows the parameters, never snapped
/// coordinate equality: an exit before the segment end closes a piece and an
/// entry after its start opens one. Degenerate entries (a corner or a single
/// vertex on the bound) contribute no edge.
pub(crate) fn for_each_piece(
    line: &[IntPoint],
    rect: BaseRect,
    piece: &mut Vec<IntPoint>,
    emit: impl FnMut(&[IntPoint]),
) {
    for_each_piece_of(line, 0..line.len().saturating_sub(1), rect, piece, emit);
}

/// [`for_each_piece`] restricted to the ascending segment indices `segments`
/// (segment `i` runs from `line[i]` to `line[i + 1]`). Every omitted segment
/// must miss `rect` - `segment` would return `None` for it - so its only
/// effect in the whole-line walk, closing the current piece, is reproduced by
/// flushing at each index gap. The output is then identical to the
/// whole-line walk.
pub(crate) fn for_each_piece_of(
    line: &[IntPoint],
    segments: impl IntoIterator<Item = usize>,
    rect: BaseRect,
    piece: &mut Vec<IntPoint>,
    mut emit: impl FnMut(&[IntPoint]),
) {
    piece.clear();
    let mut flush = |piece: &mut Vec<IntPoint>| {
        if piece.len() >= 2 {
            emit(piece);
        }
        piece.clear();
    };
    let mut next = None;
    for i in segments {
        if next.is_some_and(|n| n != i) {
            flush(piece);
        }
        next = Some(i + 1);
        let (a, b) = (line[i], line[i + 1]);
        let Some((entry, exit)) = segment(a, b, rect) else {
            flush(piece);
            continue;
        };
        if entry.num != 0 {
            flush(piece);
        }
        if piece.is_empty() {
            piece.push(if entry.num == 0 { a } else { entry.point(a, b) });
        }
        let leaves = exit.num != exit.den;
        let end = if leaves { exit.point(a, b) } else { b };
        if piece.last() != Some(&end) {
            piece.push(end);
        }
        if leaves {
            flush(piece);
        }
    }
    flush(piece);
}
