//! Longitude lifting shared by ways and relations.

use rustc_hash::FxHashMap;
use std::collections::{VecDeque, hash_map::Entry};

use crate::geometry::projection::{Point, project_e7};
use crate::geometry::simplify::least_rotation_by;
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
    pub(crate) winds: bool,
}

/// Lift a way's projected points by whole worlds from its E7 deltas, without
/// moving any point: masks and the source start keep their indices. A closed
/// way lifts from the least rotation of its E7 cycle, so a winding ring puts
/// its discontinuity on the edge entering that start; its closing point is
/// set to the lifted first point.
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
        result.winds = world + step(previous, coords[start].lon) != 0;
        points[len] = points[0];
    }
    result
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
