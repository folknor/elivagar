//! Segment-to-cell routing for line clipping. Clipping every segment of a line
//! against every cell of its cover costs segments times cells, while a long
//! diagonal meets only on the order of its length in cells. The router lists,
//! per segment, a superset of the cover cells whose closed buffered rect the
//! closed segment can meet; the exact clipper then decides each listed pair,
//! and `clip::for_each_piece_of` reproduces the whole-line walk from the
//! listed segments alone.

use super::IntPoint;
use super::OSM_GRID;
use super::cover::cover_axis;
use crate::geometry::poly::frame::grid::CellRange;
use crate::geometry::poly::space::TILE_BUFFER_I32;
use crate::tiling::MAX_ZOOM;

/// Incidence pairs one line may materialize (8 bytes each). A line needing
/// more falls back to the streaming per-cell walk, whose scratch does not grow
/// with the pair count; an oscillating line can meet a cell many times while
/// emitting nothing there.
const MAX_PAIRS: usize = 1 << 22;

/// Fill `pairs` with `(row-major cell index within cover) << 32 | segment`,
/// sorted, each pair once. `false` (with `pairs` cleared) when the pair count
/// would pass [`MAX_PAIRS`] or a segment index does not fit 32 bits; the
/// caller then walks every cell.
pub(crate) fn route(
    line: &[IntPoint],
    cover: CellRange<MAX_ZOOM>,
    z: u8,
    pairs: &mut Vec<u64>,
) -> bool {
    pairs.clear();
    if u32::try_from(line.len()).is_err() {
        return false;
    }
    let ((tx0, tx1), (ty0, ty1)) = cover.bounds();
    let width = u64::from(tx1 - tx0 + 1);
    let size = OSM_GRID.tile_size(z);
    let buffer = i64::from(TILE_BUFFER_I32) << OSM_GRID.shift(z);
    for (i, edge) in line.windows(2).enumerate() {
        let (a, b) = (edge[0], edge[1]);
        let (ax, ay, bx, by) = (
            i64::from(a.x),
            i64::from(a.y),
            i64::from(b.x),
            i64::from(b.y),
        );
        let Some((cx0, cx1)) = cover_axis(ax.min(bx), ax.max(bx), z) else {
            continue;
        };
        let (cx0, cx1) = (cx0.max(tx0), cx1.min(tx1));
        for tx in cx0..=cx1 {
            // The closed buffered column strip, intersected with the
            // segment's closed x range.
            let strip_lo = i64::from(tx) * size - buffer;
            let strip_hi = (i64::from(tx) + 1) * size + buffer;
            let lo = ax.min(bx).max(strip_lo);
            let hi = ax.max(bx).min(strip_hi);
            if lo > hi {
                continue;
            }
            let (ylo, yhi) = if ax == bx {
                (ay.min(by), ay.max(by))
            } else {
                let (l0, l1) = y_at(ax, ay, bx, by, lo);
                let (h0, h1) = y_at(ax, ay, bx, by, hi);
                (l0.min(h0), l1.max(h1))
            };
            let Some((cy0, cy1)) = cover_axis(ylo, yhi, z) else {
                continue;
            };
            let (cy0, cy1) = (cy0.max(ty0), cy1.min(ty1));
            if cy0 > cy1 {
                continue;
            }
            if pairs.len() + (cy1 - cy0 + 1) as usize > MAX_PAIRS {
                pairs.clear();
                return false;
            }
            for ty in cy0..=cy1 {
                let cell = u64::from(ty - ty0) * width + u64::from(tx - tx0);
                pairs.push((cell << 32) | i as u64);
            }
        }
    }
    pairs.sort_unstable();
    true
}

/// Floor and ceiling of the segment's y at `x`, exact in `i128`. `x` lies in
/// the segment's x range and the segment is not vertical.
fn y_at(ax: i64, ay: i64, bx: i64, by: i64, x: i64) -> (i64, i64) {
    let mut num = i128::from(x - ax) * i128::from(by - ay);
    let mut den = i128::from(bx - ax);
    if den < 0 {
        (num, den) = (-num, -den);
    }
    let (q, r) = (num.div_euclid(den), num.rem_euclid(den));
    let floor = i128::from(ay) + q;
    let ceil = if r == 0 { floor } else { floor + 1 };
    (
        i64::try_from(floor).expect("y within the segment's range"),
        i64::try_from(ceil).expect("y within the segment's range"),
    )
}
