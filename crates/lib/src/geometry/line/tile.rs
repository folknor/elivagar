use super::{IntPoint, OSM_GRID};
use crate::geometry::poly::frame::grid::Cell;
use crate::geometry::poly::space::{TILE_EXTENT_I32, shift_round};
use crate::geometry::polygon::RENDER_PX;
use crate::tiling::MAX_ZOOM;

// `shift_round` requires a nonzero shift, so the top zoom is the identity.
#[inline]
fn localize(p: IntPoint, shift: u8, ox: i32, oy: i32) -> (i32, i32) {
    if shift == 0 {
        (p.x - ox, p.y - oy)
    } else {
        (shift_round(p.x, shift) - ox, shift_round(p.y, shift) - oy)
    }
}

fn origin(tx: u32, ty: u32) -> (i32, i32) {
    let axis = |t| i32::try_from(t).expect("OSM tile index fits i32") * TILE_EXTENT_I32;
    (axis(tx), axis(ty))
}

pub(crate) fn localize_point(p: IntPoint, z: u8, tx: u32, ty: u32) -> (i32, i32) {
    let (ox, oy) = origin(tx, ty);
    localize(p, OSM_GRID.shift(z), ox, oy)
}

pub(crate) fn localize_piece(piece: &[IntPoint], cell: Cell<MAX_ZOOM>, out: &mut Vec<(i32, i32)>) {
    let (ox, oy) = origin(cell.tx(), cell.ty());
    let shift = OSM_GRID.shift(cell.z());
    out.clear();
    out.reserve(piece.len());
    for &p in piece {
        let p = localize(p, shift, ox, oy);
        if out.last() != Some(&p) {
            out.push(p);
        }
    }
}

/// Minimum line length squared in tile extent units (1 pixel = 16 extent units).
/// A line whose squared bounding box diagonal is below this is sub-pixel and invisible.
pub const MIN_LINE_EXTENT_SQ: i64 = RENDER_PX.get() * RENDER_PX.get();

/// Check if a linestring's bounding box diagonal is shorter than 1 pixel.
/// Returns true if the feature is too small and should be dropped.
pub(crate) fn line_is_subpixel(coords: &[(i32, i32)]) -> bool {
    if coords.len() < 2 {
        return true;
    }
    let (mut min_x, mut min_y) = coords[0];
    let (mut max_x, mut max_y) = (min_x, min_y);
    for &(x, y) in &coords[1..] {
        if x < min_x {
            min_x = x;
        }
        if x > max_x {
            max_x = x;
        }
        if y < min_y {
            min_y = y;
        }
        if y > max_y {
            max_y = y;
        }
    }
    let dx = i64::from(max_x) - i64::from(min_x);
    let dy = i64::from(max_y) - i64::from(min_y);
    // Reject long axes before squaring so full-range i32 inputs cannot overflow.
    if dx >= RENDER_PX.get() || dy >= RENDER_PX.get() {
        return false;
    }
    dx * dx + dy * dy < MIN_LINE_EXTENT_SQ
}

#[cfg(test)]
mod subpixel_tests {
    use super::line_is_subpixel;

    #[test]
    fn full_coordinate_range_is_visible() {
        for coords in [
            [(i32::MIN, 0), (i32::MAX, 0)],
            [(0, i32::MIN), (0, i32::MAX)],
            [(i32::MIN, i32::MIN), (i32::MAX, i32::MAX)],
        ] {
            assert!(!line_is_subpixel(&coords));
        }
    }

    #[test]
    fn diagonal_controls_subpixel_threshold() {
        assert!(line_is_subpixel(&[(0, 0), (15, 0)]));
        assert!(!line_is_subpixel(&[(0, 0), (16, 0)]));
        assert!(line_is_subpixel(&[(0, 0), (11, 11)]));
        assert!(!line_is_subpixel(&[(0, 0), (12, 12)]));
        assert!(line_is_subpixel(&[
            (i32::MIN, i32::MIN),
            (i32::MIN + 1, i32::MIN + 1),
        ]));
    }
}
