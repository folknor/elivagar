use super::{BaseLine, OSM_GRID};
use crate::geometry::poly::frame::grid::Unrepresentable;
use crate::geometry::projection::Point;

/// Quantize one world copy through the polygon quantizer's rounding and
/// refusal rule, collapsing consecutive equal points with their pins OR-ed.
/// `start_required` pins index 0. A closed copy folds its closing pin into
/// the start and keeps `closed` even when it dedups to two points.
pub(crate) fn quantize_line(
    src: &[Point],
    pins: &[bool],
    closed: bool,
    start_required: bool,
    out: &mut BaseLine,
) -> Result<(), Unrepresentable> {
    out.points.clear();
    out.pins.clear();
    out.closed = closed;
    for (i, &point) in src.iter().enumerate() {
        let p = OSM_GRID.quantize_point(point)?;
        let pinned = pins.get(i).copied().unwrap_or(false) || (i == 0 && start_required);
        out.push(p, pinned);
    }
    if closed {
        out.close_cycle();
    }
    Ok(())
}
