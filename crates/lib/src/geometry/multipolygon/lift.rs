//! Longitude lifting shared by ways and relations.

use rustc_hash::FxHashMap;
use std::collections::{VecDeque, hash_map::Entry};

use crate::geometry::projection::{Point, project_e7};
use crate::geometry::rotation::least_rotation_by;
use crate::node_index::LatLonE7;

use super::graph::Cycle;

pub(super) const WORLD: i64 = 3_600_000_000;
pub(super) type Position = (i32, i32);

pub(super) fn position(p: LatLonE7) -> Position {
    (p.lon, p.lat)
}

fn step(from: i32, to: i32) -> i64 {
    let delta = i64::from(to) - i64::from(from);
    i64::from(delta < -WORLD / 2) - i64::from(delta > WORLD / 2)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WayLift {
    pub(crate) crosses: bool,
    /// Set for a closed way whose cycle winds the world.
    pub(crate) winding: Option<Winding>,
}

/// A closed way's net longitude winding, closing edge included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Winding {
    /// The least-rotation index the lift walked from.
    pub(crate) start: usize,
    /// Net whole worlds travelled round the cycle, never zero.
    pub(crate) worlds: i64,
}

/// Lift a way's projected points by whole worlds from its E7 deltas, without
/// moving any point: masks and the source start keep their indices. A closed
/// way lifts from the least rotation of its E7 cycle, so a winding ring puts
/// its discontinuity on the edge entering that start; its closing point is
/// set to the lifted first point. A winding ring has no planar interior and
/// that closing edge is not one it travels: the caller reads `winding` and
/// draws it as the open line [`unroll_winding`] builds.
///
/// A zero-net ring is filled however many worlds its lift spans, with no
/// span refusal as relations have: a ring simple on the longitude cylinder
/// lifts to a curve disjoint from its whole-world translates, and equal
/// areas rule out nesting, so the emitted copies' interiors never overlap.
/// An exact half-world edge keeps its signed delta, so respelling a seam
/// vertex between +180 and -180 can decide whether a ring winds; the data
/// holds nothing better to choose the arc by.
pub(crate) fn lift_way(coords: &[LatLonE7], points: &mut [Point], closed: bool) -> WayLift {
    debug_assert_eq!(coords.len(), points.len());
    let mut result = WayLift::default();
    let len = coords.len().saturating_sub(usize::from(closed));
    if len < 2 {
        return result;
    }
    if !coords
        .windows(2)
        .any(|edge| step(edge[0].lon, edge[1].lon) != 0)
    {
        if closed {
            points[len] = points[0];
        }
        return result;
    }
    result.crosses = true;
    let start = if closed {
        least_rotation_by(len, |i, j| position(coords[i]).cmp(&position(coords[j])))
    } else {
        0
    };
    let mut world = 0;
    let mut previous = coords[start].lon;
    for i in (start + 1..len).chain(0..start) {
        world += step(previous, coords[i].lon);
        #[allow(clippy::cast_precision_loss)]
        {
            points[i].x += world as f64;
        }
        previous = coords[i].lon;
    }
    if closed {
        let worlds = world + step(previous, coords[start].lon);
        if worlds != 0 {
            result.winding = Some(Winding { start, worlds });
        }
        points[len] = points[0];
    }
    result
}

/// Unroll a lifted winding closed way into the open line it travels: from the
/// canonical start round the cycle and back to that start shifted by the net
/// worlds, so the closing edge is the real one rather than a chord back
/// across the world. `points` and `pins` are the closed way as [`lift_way`]
/// left it (closing point included). The closing vertex's pin folds into the
/// first vertex, which both endpoints then carry. With `pin_source_start`
/// the source's first vertex is pinned wherever the rotation puts it. For a
/// fixed set of required vertices the result is independent of the source
/// start.
pub(crate) fn unroll_winding(
    points: &[Point],
    pins: &[bool],
    winding: Winding,
    pin_source_start: bool,
    out_points: &mut Vec<Point>,
    out_pins: &mut Vec<bool>,
) {
    debug_assert_eq!(points.len(), pins.len());
    let len = points.len() - 1;
    let pin = |i: usize| pins[i] || (i == 0 && (pins[len] || pin_source_start));
    out_points.clear();
    out_pins.clear();
    for i in (winding.start..len).chain(0..winding.start) {
        out_points.push(points[i]);
        out_pins.push(pin(i));
    }
    let mut end = points[winding.start];
    #[allow(clippy::cast_precision_loss)]
    {
        end.x += winding.worlds as f64;
    }
    out_points.push(end);
    out_pins.push(pin(winding.start));
}

pub(super) struct Lifted {
    pub(super) lon: i64,
    pub(super) merc: Point,
}

pub(super) type LiftedVertices = FxHashMap<Position, Lifted>;

fn cycle_edges(cycle: &Cycle) -> impl Iterator<Item = (Position, Position)> + '_ {
    cycle
        .points
        .iter()
        .copied()
        .zip(cycle.points.iter().copied().cycle().skip(1))
}

#[allow(clippy::cast_precision_loss)]
fn project((lon, lat): Position, offset: i64) -> Lifted {
    let mut merc = project_e7(lat, lon);
    merc.x += offset as f64;
    Lifted {
        lon: i64::from(lon) + offset * WORLD,
        merc,
    }
}

#[hotpath::measure]
pub(super) fn lift_cycles(cycles: &[Cycle]) -> Option<LiftedVertices> {
    let points = || cycles.iter().flat_map(|cycle| cycle.points.iter().copied());
    let (min, max) = points().fold((i64::MAX, i64::MIN), |(min, max), (lon, _)| {
        (min.min(i64::from(lon)), max.max(i64::from(lon)))
    });
    if cycles.is_empty() || max - min <= WORLD / 2 {
        // Every edge keeps its signed delta and every group fits in one
        // world. All vertices already have the offset of their anchor.
        let mut lifted = LiftedVertices::default();
        for point in points() {
            lifted.entry(point).or_insert_with(|| project(point, 0));
        }
        return Some(lifted);
    }

    let mut neighbors: FxHashMap<Position, Vec<Position>> = FxHashMap::default();
    for (a, b) in cycles.iter().flat_map(cycle_edges) {
        neighbors.entry(a).or_default().push(b);
        neighbors.entry(b).or_default().push(a);
    }
    let mut anchors: Vec<_> = neighbors.keys().copied().collect();
    anchors.sort_unstable();
    let mut offsets = FxHashMap::default();
    let mut queue = VecDeque::new();
    for anchor in anchors {
        if let Entry::Vacant(entry) = offsets.entry(anchor) {
            entry.insert(0);
        } else {
            continue;
        }
        queue.push_back((anchor, 0));
        let mut min = i64::from(anchor.0);
        let mut max = min;
        while let Some((a, offset)) = queue.pop_front() {
            let lon = i64::from(a.0) + offset * WORLD;
            min = min.min(lon);
            max = max.max(lon);
            if max - min >= WORLD {
                return None;
            }
            for &b in &neighbors[&a] {
                let expected = offset + step(a.0, b.0);
                match offsets.entry(b) {
                    Entry::Vacant(entry) => {
                        entry.insert(expected);
                        queue.push_back((b, expected));
                    }
                    Entry::Occupied(entry) if *entry.get() != expected => return None,
                    _ => {}
                }
            }
        }
    }
    Some(
        offsets
            .into_iter()
            .map(|(point, offset)| (point, project(point, offset)))
            .collect(),
    )
}
