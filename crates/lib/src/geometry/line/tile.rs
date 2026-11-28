use super::{IntPoint, OSM_GRID};
use crate::geometry::poly::frame::grid::Cell;
use crate::geometry::poly::space::{TILE_BUFFER_I32, TILE_EXTENT_I32, shift_round};
use crate::geometry::polygon::RENDER_PX;
use crate::geometry::tile_geom::LineEnds;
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

pub(crate) fn localize_piece(
    piece: &[IntPoint],
    cell: Cell<MAX_ZOOM>,
    out: &mut Vec<(i32, i32)>,
) -> LineEnds {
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
    let on_bound = |&(x, y): &(i32, i32)| {
        const LO: i32 = -TILE_BUFFER_I32;
        const HI: i32 = TILE_EXTENT_I32 + TILE_BUFFER_I32;
        x == LO || x == HI || y == LO || y == HI
    };
    LineEnds {
        start_on_bound: out.first().is_some_and(on_bound),
        end_on_bound: out.last().is_some_and(on_bound),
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

#[cfg(test)]
#[test]
fn line_flags_match_on_clip_boundary() {
    // The legacy merger used this predicate on final localized coordinates.
    let legacy = |&(x, y): &(i32, i32)| matches!(x, -128 | 4224) || matches!(y, -128 | 4224);
    for z in 0..=MAX_ZOOM {
        let cell = OSM_GRID.cell(z, 0, 0).expect("valid cell");
        let grid_step = 1 << OSM_GRID.shift(z);
        let p = |x, y| IntPoint::new(x * grid_step, y * grid_step);
        for piece in [
            vec![p(-128, 512), p(0, 512), p(4224, 512)],
            vec![p(512, 0), p(512, 4224)],
            vec![p(512, -128), p(512, -128), p(512, 0)],
            vec![p(-127, 5), p(4223, 6)],
        ] {
            let mut points = Vec::new();
            let flags = localize_piece(&piece, cell, &mut points);
            assert_eq!(flags.start_on_bound, points.first().is_some_and(legacy));
            assert_eq!(flags.end_on_bound, points.last().is_some_and(legacy));
        }
        let rect = OSM_GRID.buffered_rect(cell);
        let crossing = [
            IntPoint::new(rect.min_x() - 1, 0),
            IntPoint::new(rect.max_x() + 1, 1),
        ];
        let mut clipped = Vec::new();
        let mut localized = Vec::new();
        super::clip::for_each_piece(&crossing, rect, &mut clipped, |piece| {
            let flags = localize_piece(piece, cell, &mut localized);
            assert!(flags.start_on_bound && flags.end_on_bound);
            assert_eq!(flags.start_on_bound, localized.first().is_some_and(legacy));
            assert_eq!(flags.end_on_bound, localized.last().is_some_and(legacy));
        });
        assert_eq!(localized.len(), 2);
    }
}
