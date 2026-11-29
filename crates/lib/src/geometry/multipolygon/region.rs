//! Resolve roles before quantization, then fill and compose integer regions.

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::BTreeMap;

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::{SmallVec, smallvec};

use crate::geometry::poly::frame::{Base, grid::Unrepresentable};
use crate::geometry::poly::polygon::Rect;
use crate::geometry::poly::{Contour, IntEmitScratch, IntPoint, boolean};
use crate::geometry::rotation::least_rotation_by;
use crate::geometry::{self, projection::Point};
use crate::tiling::MAX_ZOOM;

use super::graph::Cycle;
use super::lift::{LiftedVertices, Position, WORLD, position};
use super::{
    AssemblyStats, BasePins, BasePolygon, Component, GRID, MemberRole, MemberWay, Pins, WORLD_BASE,
};

type Bounds = Rect<Base<MAX_ZOOM>>;

fn nearest_world(delta: i64, world: i64) -> i64 {
    // The delta is between twice the bbox centres. Round ties away from zero.
    (delta + world * delta.signum()) / (2 * world)
}

/// Blank cycles scan every cycle. A spatial index over candidate
/// containers was weighed and refused on measurement: on a Norway
/// locations build at 908af86 this whole function took 17 ms of
/// instrumented thread time across 745k relations, against about 420 s
/// for relation processing. The scan is quadratic only in cheap bbox
/// rejects for relations with many disjoint blank rings, a shape that
/// workload does not exercise. Containment results cannot be shared with
/// host pairing either: this test samples lifted float cycles, while
/// `assignments` decides exact containment between quantized, parity-filled
/// regions that need not correspond one to one with cycles.
fn assign_roles(cycles: &mut [Cycle], lifted: &LiftedVertices) {
    if cycles.iter().all(|cycle| cycle.role != MemberRole::Blank) {
        return;
    }
    let rings: Vec<_> = cycles
        .iter()
        .map(|cycle| {
            let points: Vec<_> = cycle.points.iter().map(|p| lifted[p].merc).collect();
            let bbox = geometry::tiles::merc_bbox(&points);
            let (mut min, mut max) = (i64::MAX, i64::MIN);
            for point in &cycle.points {
                let lon = lifted[point].lon;
                min = min.min(lon);
                max = max.max(lon);
            }
            (points, bbox, min, max)
        })
        .collect();
    for (i, cycle) in cycles
        .iter_mut()
        .enumerate()
        .filter(|(_, c)| c.role == MemberRole::Blank)
    {
        let (inner, ib, imin, imax) = &rings[i];
        let depth = rings
            .iter()
            .enumerate()
            .filter(|(j, (outer, ob, omin, omax))| {
                if i == *j || ib.min_y < ob.min_y || ib.max_y > ob.max_y {
                    return false;
                }
                let world = nearest_world(omin + omax - imin - imax, WORLD);
                let shift = world * WORLD;
                imin + shift >= *omin
                    && imax + shift <= *omax
                    && ring_contains_ring(outer, inner, world as f64)
            })
            .count();
        cycle.role = if depth % 2 == 0 {
            MemberRole::Outer
        } else {
            MemberRole::Inner
        };
    }
}

fn shared_positions(members: &[MemberWay]) -> FxHashSet<Position> {
    let mut shared = FxHashSet::default();
    if members.len() < 2 {
        return shared;
    }
    let mut seen = FxHashSet::default();
    let mut local = FxHashSet::default();
    for member in members.iter().filter(|member| member.coords.len() >= 2) {
        let closed = member.coords.first() == member.coords.last();
        local.extend(
            member.coords[..member.coords.len() - usize::from(closed)]
                .iter()
                .copied()
                .map(position),
        );
        for p in local.drain() {
            if !seen.insert(p) {
                shared.insert(p);
            }
        }
    }
    shared
}

fn root(parents: &mut [usize], mut i: usize) -> usize {
    while parents[i] != i {
        parents[i] = parents[parents[i]];
        i = parents[i];
    }
    i
}

/// Parity networks. Outer cycles fill by parity only within their unit
/// (see `Cycle::unit`), so outers the mapper drew as separate rings stay
/// separate hosts and separate components even where they share nodes and
/// overlap: they fill as a union where they are drawn, the way a nonzero
/// renderer fills two overlapping polygons. Parity over every outer sharing
/// a position used to cancel such overlaps, erasing for example the blocks
/// relation 73804 maps both in its outline and as separate outers.
///
/// Inner cycles still join by any shared exact E7 position. Splitting them
/// changes the subtraction, not only the fill: two nested inners sharing a
/// vertex clip their annulus as one network but the whole larger ring as
/// two, and an inner network that a shell mostly contains keeps its
/// outside part empty where a separate piece outside the shell would be
/// promoted to fill.
fn networks(cycles: &[Cycle]) -> BTreeMap<usize, Vec<&Cycle>> {
    let mut parents: Vec<_> = (0..cycles.len()).collect();
    let mut seen = FxHashMap::default();
    let mut units = FxHashMap::default();
    for (i, cycle) in cycles.iter().enumerate() {
        if cycle.role == MemberRole::Outer {
            if let Some(j) = units.insert(cycle.unit, i) {
                let a = root(&mut parents, i);
                let b = root(&mut parents, j);
                parents[a.max(b)] = a.min(b);
            }
            continue;
        }
        for &point in &cycle.points {
            if let Some(j) = seen.insert((cycle.role, point), i) {
                let a = root(&mut parents, i);
                let b = root(&mut parents, j);
                parents[a.max(b)] = a.min(b);
            }
        }
    }
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (i, cycle) in cycles.iter().enumerate() {
        groups.entry(root(&mut parents, i)).or_default().push(cycle);
    }
    groups
}

struct Region {
    polygon: BasePolygon,
    network: usize,
    bounds: Bounds,
    area: i128,
    boundary: OnceCell<Box<BoundaryIndex>>,
}

/// Net doubled area: outers are positive and holes negative once normalized.
fn twice_area(polygon: &BasePolygon) -> i128 {
    polygon
        .rings()
        .map(|(_, ring)| crate::geometry::poly::ring::signed_area_2x(ring).get())
        .sum()
}

fn bbox_key(rect: Bounds) -> (i32, i32, i32, i32) {
    (rect.min_x(), rect.min_y(), rect.max_x(), rect.max_y())
}

fn contour_key(ring: &[IntPoint]) -> impl Iterator<Item = IntPoint> + '_ {
    let start = least_rotation_by(ring.len(), |i, j| ring[i].cmp(&ring[j]));
    ring[start..].iter().chain(&ring[..start]).copied()
}

fn order(a: &BasePolygon, b: &BasePolygon) -> Ordering {
    let holes = |poly: &BasePolygon| {
        let mut keys: Vec<Vec<_>> = poly
            .holes()
            .iter()
            .map(|ring| contour_key(ring).collect())
            .collect();
        keys.sort_unstable();
        keys
    };
    bbox_key(a.bbox())
        .cmp(&bbox_key(b.bbox()))
        .then_with(|| contour_key(a.outer()).cmp(contour_key(b.outer())))
        .then_with(|| holes(a).cmp(&holes(b)))
}

fn aligned_shift(target: Bounds, moving: Bounds) -> i64 {
    let twice_center = |r: Bounds| i64::from(r.min_x()) + i64::from(r.max_x());
    nearest_world(twice_center(target) - twice_center(moving), WORLD_BASE) * WORLD_BASE
}

fn overlaps(a: Bounds, b: Bounds, shift: i64) -> bool {
    i64::from(a.min_x()) <= i64::from(b.max_x()) + shift
        && i64::from(a.max_x()) >= i64::from(b.min_x()) + shift
        && a.min_y() <= b.max_y()
        && a.max_y() >= b.min_y()
}

fn contains(a: Bounds, b: Bounds, shift: i64) -> bool {
    i64::from(a.min_x()) <= i64::from(b.min_x()) + shift
        && i64::from(a.max_x()) >= i64::from(b.max_x()) + shift
        && a.min_y() <= b.min_y()
        && a.max_y() >= b.max_y()
}

/// Edge envelopes ordered by y in a packed binary tree. A host reuses this
/// for all inner candidates, so a large outline need not be scanned for each.
struct BoundaryIndex {
    edges: Vec<(IntPoint, IntPoint)>,
    nodes: Vec<BoundaryNode>,
}

struct BoundaryNode {
    bounds: Bounds,
    entries: BoundaryEntries,
}

enum BoundaryEntries {
    Edges(std::ops::Range<usize>),
    Nodes([usize; 2]),
}

impl BoundaryIndex {
    fn new(polygon: &BasePolygon) -> Self {
        Self::from_rings(polygon.rings().map(|(_, ring)| ring))
    }

    fn from_rings<'a>(rings: impl Iterator<Item = &'a Contour>) -> Self {
        let mut edges: Vec<_> = rings
            .flat_map(|ring| {
                ring.iter()
                    .copied()
                    .zip(ring.iter().copied().cycle().skip(1))
            })
            .collect();
        edges.sort_unstable_by_key(|(a, b)| i64::from(a.y) + i64::from(b.y));
        let mut index = Self {
            edges,
            nodes: Vec::new(),
        };
        index.build(0..index.edges.len());
        index
    }

    fn build(&mut self, range: std::ops::Range<usize>) -> usize {
        let (bounds, entries) = if range.len() <= 16 {
            let bounds = self.edges[range.clone()]
                .iter()
                .map(|(a, b)| {
                    Rect::new(
                        GRID.space(),
                        a.x.min(b.x),
                        a.y.min(b.y),
                        a.x.max(b.x),
                        a.y.max(b.y),
                    )
                })
                .reduce(boundary_union)
                .expect("nonempty boundary leaf");
            (bounds, BoundaryEntries::Edges(range))
        } else {
            let mid = range.start + range.len() / 2;
            let left = self.build(range.start..mid);
            let right = self.build(mid..range.end);
            (
                boundary_union(self.nodes[left].bounds, self.nodes[right].bounds),
                BoundaryEntries::Nodes([left, right]),
            )
        };
        let id = self.nodes.len();
        self.nodes.push(BoundaryNode { bounds, entries });
        id
    }

    fn query(
        &self,
        id: usize,
        bounds: Bounds,
        probe: &mut impl FnMut(IntPoint, IntPoint) -> Option<()>,
    ) -> Option<()> {
        let node = &self.nodes[id];
        if node.bounds.max_x() < bounds.min_x()
            || node.bounds.max_y() < bounds.min_y()
            || node.bounds.min_y() > bounds.max_y()
        {
            return Some(());
        }
        match &node.entries {
            BoundaryEntries::Edges(range) => {
                for &(a, b) in &self.edges[range.clone()] {
                    probe(a, b)?;
                }
            }
            BoundaryEntries::Nodes([left, right]) => {
                self.query(*left, bounds, probe)?;
                self.query(*right, bounds, probe)?;
            }
        }
        Some(())
    }
}

fn boundary_union(a: Bounds, b: Bounds) -> Bounds {
    Rect::new(
        GRID.space(),
        a.min_x().min(b.min_x()),
        a.min_y().min(b.min_y()),
        a.max_x().max(b.max_x()),
        a.max_y().max(b.max_y()),
    )
}

/// The box interior is wholly filled or empty if it has no host boundary.
/// Test the open box and classify a half-grid sample inside it. A boundary
/// confined to the box edge cannot change containment of the inner area.
struct BoxProbe {
    min_x: i64,
    min_y: i64,
    max_x: i64,
    max_y: i64,
    inside: bool,
    boundary_clear: bool,
}

impl BoxProbe {
    fn edge(&mut self, a: IntPoint, b: IntPoint) -> Option<()> {
        let (ax, ay, bx, by) = (
            i64::from(a.x),
            i64::from(a.y),
            i64::from(b.x),
            i64::from(b.y),
        );
        let (dx, dy) = (bx - ax, by - ay);
        if ax.min(bx) <= self.max_x
            && ax.max(bx) >= self.min_x
            && ay.min(by) <= self.max_y
            && ay.max(by) >= self.min_y
        {
            self.boundary_clear = false;
        }
        if ax.min(bx) < self.max_x
            && ax.max(bx) > self.min_x
            && ay.min(by) < self.max_y
            && ay.max(by) > self.min_y
        {
            // The interval tests above cover the box axes. The line through
            // this edge is the remaining separating axis for segment vs box.
            let (lo_x, hi_x) = if dy >= 0 {
                (self.max_x, self.min_x)
            } else {
                (self.min_x, self.max_x)
            };
            let (lo_y, hi_y) = if dx >= 0 {
                (self.min_y, self.max_y)
            } else {
                (self.max_y, self.min_y)
            };
            let side = |x, y| dx * (y - ay) - dy * (x - ax);
            if side(lo_x, lo_y) < 0 && side(hi_x, hi_y) > 0 {
                return None;
            }
        }
        // The ray is at (min_x + 0.5, min_y + 0.5). Double the sample
        // differences to retain exact ties at the half-grid coordinate.
        if (ay > self.min_y) != (by > self.min_y) {
            let x = (2 * (self.min_x - ax) + 1) * dy;
            let y = (2 * (self.min_y - ay) + 1) * dx;
            if (dy > 0 && x < y) || (dy < 0 && x > y) {
                self.inside = !self.inside;
            }
        }
        Some(())
    }
}

fn visit_boundary(
    outer: &Region,
    bounds: Bounds,
    mut probe: impl FnMut(IntPoint, IntPoint) -> Option<()>,
) -> Option<()> {
    if outer.polygon.vertex_count() >= 128 {
        let index = outer
            .boundary
            .get_or_init(|| Box::new(BoundaryIndex::new(&outer.polygon)));
        return index.query(index.nodes.len() - 1, bounds, &mut probe);
    }
    for (_, ring) in outer.polygon.rings() {
        for (&a, &b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
            probe(a, b)?;
        }
    }
    Some(())
}

fn shift_bounds(bounds: Bounds, shift: i64) -> Option<Bounds> {
    let x = |v| i32::try_from(i64::from(v) + shift).ok();
    Some(Rect::new(
        GRID.space(),
        x(bounds.min_x())?,
        bounds.min_y(),
        x(bounds.max_x())?,
        bounds.max_y(),
    ))
}

#[hotpath::measure]
fn contained_box(outer: &Region, bounds: Bounds) -> Option<(bool, bool)> {
    let mut probe = BoxProbe {
        min_x: i64::from(bounds.min_x()),
        max_x: i64::from(bounds.max_x()),
        min_y: i64::from(bounds.min_y()),
        max_y: i64::from(bounds.max_y()),
        inside: false,
        boundary_clear: true,
    };
    visit_boundary(outer, bounds, |a, b| probe.edge(a, b))?;
    Some((probe.inside, probe.boundary_clear))
}

fn oriented_line(a: IntPoint, b: IntPoint, p: IntPoint, shift: i64) -> i64 {
    let dx = i64::from(b.x) - i64::from(a.x);
    let dy = i64::from(b.y) - i64::from(a.y);
    dx * (i64::from(p.y) - i64::from(a.y)) - dy * (i64::from(p.x) + shift - i64::from(a.x))
}

fn contours_touch(a: IntPoint, b: IntPoint, c: IntPoint, d: IntPoint, shift: i64) -> bool {
    let straddles = |p: i64, q: i64| p == 0 || q == 0 || p.signum() != q.signum();
    i64::from(a.x.min(b.x)) <= i64::from(c.x.max(d.x)) + shift
        && i64::from(a.x.max(b.x)) >= i64::from(c.x.min(d.x)) + shift
        && a.y.min(b.y) <= c.y.max(d.y)
        && a.y.max(b.y) >= c.y.min(d.y)
        && straddles(oriented_line(a, b, c, shift), oriented_line(a, b, d, shift))
        && straddles(
            oriented_line(c, d, a, -shift),
            oriented_line(c, d, b, -shift),
        )
}

/// An inner shell this long gets an edge index for the shell certificate.
/// Below it, scanning the shell per host edge is cheaper than building one.
const SHELL_INDEX_MIN: usize = 65;

/// A host edge can cross the inner's bbox without touching the inner.
/// Prove separation using the actual edges before sending that case to
/// Difference. A host contour entirely inside the inner shell also
/// invalidates the certificate. Once no host edge touches the shell, a
/// host vertex lies strictly inside or strictly outside it, so the ray
/// parity over the shell index decides the same as `point_in_contour`.
///
/// On a Norway locations build at 488c83e, shells over 64 vertices were
/// 37630 of the 37803 containment cases that reached Difference, which
/// cost 23.8 s at about 630 us each, when this certificate was capped at
/// 64 vertices; short shells it rejects were the other 173.
#[hotpath::measure]
fn contained_shell(
    outer: &Region,
    inner: &Region,
    shell: &OnceCell<BoundaryIndex>,
    bounds: Bounds,
    shift: i64,
) -> Option<(bool, bool)> {
    let ring = inner.polygon.outer();
    let shell = (ring.len() >= SHELL_INDEX_MIN)
        .then(|| shell.get_or_init(|| BoundaryIndex::from_rings(std::iter::once(ring))));
    let sample = ring[0];
    let mut inside = false;
    visit_boundary(outer, bounds, |a, b| {
        if a.y.min(b.y) <= bounds.max_y()
            && a.y.max(b.y) >= bounds.min_y()
            && a.x.min(b.x) <= bounds.max_x()
            && a.x.max(b.x) >= bounds.min_x()
        {
            let in_box = a.x >= bounds.min_x()
                && a.x <= bounds.max_x()
                && a.y >= bounds.min_y()
                && a.y <= bounds.max_y();
            let ax = i32::try_from(i64::from(a.x) - shift).ok()?;
            if let Some(index) = shell {
                // Inner-frame envelope of the host edge.
                let edge = Rect::new(
                    GRID.space(),
                    ax.min(i32::try_from(i64::from(b.x) - shift).ok()?),
                    a.y.min(b.y),
                    ax.max(i32::try_from(i64::from(b.x) - shift).ok()?),
                    a.y.max(b.y),
                );
                index.query(index.nodes.len() - 1, edge, &mut |c, d| {
                    (!contours_touch(a, b, c, d, shift)).then_some(())
                })?;
                if in_box {
                    let p = IntPoint::new(ax, a.y);
                    let mut enclosed = false;
                    let point = Rect::new(GRID.space(), ax, a.y, ax, a.y);
                    index.query(index.nodes.len() - 1, point, &mut |c, d| {
                        if (c.y > p.y) != (d.y > p.y) {
                            let side = oriented_line(c, d, p, 0);
                            if (d.y > c.y && side > 0) || (d.y < c.y && side < 0) {
                                enclosed = !enclosed;
                            }
                        }
                        Some(())
                    });
                    if enclosed {
                        return None;
                    }
                }
            } else {
                if in_box && crate::geometry::poly::ring::point_in_contour(ax, a.y, ring) {
                    return None;
                }
                if ring
                    .iter()
                    .zip(ring.iter().cycle().skip(1))
                    .any(|(&c, &d)| contours_touch(a, b, c, d, shift))
                {
                    return None;
                }
            }
        }
        if (a.y > sample.y) != (b.y > sample.y) {
            let side = oriented_line(a, b, sample, shift);
            if (b.y > a.y && side > 0) || (b.y < a.y && side < 0) {
                inside = !inside;
            }
        }
        Some(())
    })?;
    Some((inside, true))
}

#[hotpath::measure]
fn containment_difference(
    scratch: &mut IntEmitScratch,
    inner: &BasePolygon,
    outer: &BasePolygon,
    remainder: &mut Vec<BasePolygon>,
) {
    boolean::difference_into(scratch, inner, std::slice::from_ref(outer), remainder);
}

#[hotpath::measure]
fn union_difference(
    scratch: &mut IntEmitScratch,
    inner: &BasePolygon,
    clips: &[BasePolygon],
    remainder: &mut Vec<BasePolygon>,
) {
    boolean::difference_into(scratch, inner, clips, remainder);
}

#[hotpath::measure]
fn host_difference(
    scratch: &mut IntEmitScratch,
    inner: &BasePolygon,
    clip: &BasePolygon,
    remainder: &mut Vec<BasePolygon>,
) {
    boolean::difference_into(scratch, inner, std::slice::from_ref(clip), remainder);
}

type HostAssignments = SmallVec<[(usize, i64, bool); 1]>;
type AlignedHole = (BasePolygon, usize, i64, bool);

#[hotpath::measure]
fn assignments(
    inner: &Region,
    outers: &[Region],
    scratch: &mut IntEmitScratch,
    remainder: &mut Vec<BasePolygon>,
) -> Result<HostAssignments, Unrepresentable> {
    let mut overlaps_inner = HostAssignments::new();
    let shell = OnceCell::new();
    // A linear scan over the area-sorted outers. Indexing it does not pay:
    // on a Norway locations build at 908af86 this function's 26.6 s of
    // instrumented thread time was 23.9 s of Difference, 2.7 s of
    // certificates, and about 0.07 s for the scan, bbox tests and
    // bookkeeping together. Once long shells were certified the whole
    // function took 3.4 s, so the scan stays a small share. Many disjoint holed islands in
    // one relation make the scan quadratic in bbox rejects, which that
    // workload does not exercise.
    for (index, outer) in outers.iter().enumerate() {
        let shift = aligned_shift(outer.bounds, inner.bounds);
        if contains(outer.bounds, inner.bounds, shift) {
            let mut difference_contains = || {
                let shifted;
                let aligned = if shift == 0 {
                    &inner.polygon
                } else {
                    shifted = inner.polygon.translated_x(shift)?;
                    &shifted
                };
                containment_difference(scratch, aligned, &outer.polygon, remainder);
                Ok::<_, Unrepresentable>(remainder.is_empty())
            };
            let bounds = shift_bounds(inner.bounds, shift).ok_or(Unrepresentable)?;
            let certificate = contained_box(outer, bounds)
                .or_else(|| contained_shell(outer, inner, &shell, bounds, shift));
            let (contained, isolated) = match certificate {
                Some((contained, isolated)) => {
                    #[cfg(debug_assertions)]
                    debug_assert_eq!(contained, difference_contains()?);
                    (contained, isolated)
                }
                None => (difference_contains()?, false),
            };
            if contained {
                return Ok(smallvec![(index, shift, isolated)]);
            }
        }
        if overlaps(outer.bounds, inner.bounds, shift) {
            overlaps_inner.push((index, shift, false));
        }
    }
    if overlaps_inner.is_empty() {
        return Ok(overlaps_inner);
    }
    let clips = overlaps_inner
        .iter()
        .map(|&(index, shift, _)| outers[index].polygon.translated_x(-shift))
        .collect::<Result<Vec<_>, _>>()?;
    union_difference(scratch, &inner.polygon, &clips, remainder);
    if remainder.is_empty() {
        return Ok(overlaps_inner);
    }
    // The inner reaches past every host. Quantization alone does that to a
    // hole whose vertex lies on a shell edge, so a hole is not disowned for
    // the part that sticks out: it stays a hole while at least half of its
    // area lies inside the hosts, and the part outside them fills nothing.
    let whole = twice_area(&inner.polygon);
    let outside: i128 = remainder.iter().map(twice_area).sum();
    if 2 * outside > whole {
        return Ok(SmallVec::new());
    }
    let mut hosts = HostAssignments::new();
    for (host, clip) in overlaps_inner.into_iter().zip(&clips) {
        host_difference(scratch, &inner.polygon, clip, remainder);
        if remainder.iter().map(twice_area).sum::<i128>() < whole {
            hosts.push(host);
        }
    }
    Ok(hosts)
}

/// Whether single-contour clips are pairwise separated: no two contours
/// touch, by `contours_touch`'s inclusive test, and neither of a pair lies
/// inside the other. Only pairs whose bboxes overlap are examined. Once
/// contact is excluded, a vertex of one contour is strictly inside or
/// strictly outside the other, so one vertex in each direction decides
/// nesting.
///
/// Bbox disjointness alone refused 17631 cuts costing 11.3 s on a Norway
/// locations build at 0406771, about half of compose_outer's Difference.
/// This proof does not license cutting isolated holes directly while
/// touching holes go through Difference: the integer overlay rounds and
/// snaps the crossings of a touching hole with the shell, which can move a
/// surviving shell edge onto an isolated hole that was clear of the input.
fn disjoint_clips(clips: &[BasePolygon]) -> bool {
    let mut order: Vec<_> = (0..clips.len()).map(|i| (clips[i].bbox(), i)).collect();
    order.sort_unstable_by_key(|(bbox, _)| bbox.min_x());
    let indexes: Vec<OnceCell<BoundaryIndex>> = clips.iter().map(|_| OnceCell::new()).collect();
    for (n, &(bbox, i)) in order.iter().enumerate() {
        for &(other, j) in order[n + 1..]
            .iter()
            .take_while(|(other, _)| other.min_x() <= bbox.max_x())
        {
            if !overlaps(bbox, other, 0) {
                continue;
            }
            let (a, b) = (clips[i].outer(), clips[j].outer());
            let index = indexes[j].get_or_init(|| BoundaryIndex::from_rings(std::iter::once(b)));
            let touch = a.iter().zip(a.iter().cycle().skip(1)).any(|(&c, &d)| {
                let edge = Rect::new(
                    GRID.space(),
                    c.x.min(d.x),
                    c.y.min(d.y),
                    c.x.max(d.x),
                    c.y.max(d.y),
                );
                overlaps(edge, other, 0)
                    && index
                        .query(index.nodes.len() - 1, edge, &mut |e, f| {
                            (!contours_touch(c, d, e, f, 0)).then_some(())
                        })
                        .is_none()
            });
            if touch
                || crate::geometry::poly::ring::point_in_contour(a[0].x, a[0].y, b)
                || crate::geometry::poly::ring::point_in_contour(b[0].x, b[0].y, a)
            {
                return false;
            }
        }
    }
    true
}

#[hotpath::measure]
pub(super) fn assemble(
    mut cycles: Vec<Cycle>,
    lifted: &LiftedVertices,
    members: &[MemberWay],
    pins: Pins,
    scratch: &mut IntEmitScratch,
    stats: &mut AssemblyStats,
) -> Result<Vec<Component>, Unrepresentable> {
    assign_roles(&mut cycles, lifted);
    let quantized: FxHashMap<_, _> = lifted
        .iter()
        .map(|(&position, point)| Ok((position, GRID.quantize_point(point.merc)?)))
        .collect::<Result<_, Unrepresentable>>()?;
    let shared = match pins {
        Pins::Build => shared_positions(members),
        Pins::Skip => FxHashSet::default(),
    };
    let mut pins_by_network = Vec::new();
    let mut outers = Vec::new();
    let mut inners = Vec::new();
    let mut result = Vec::new();

    for (network, group) in networks(&cycles).into_values().enumerate() {
        let role = group[0].role;
        let mut pins = BasePins::default();
        for p in group
            .iter()
            .flat_map(|cycle| &cycle.points)
            .filter(|p| shared.contains(p))
        {
            pins.insert(quantized[p]);
        }
        pins_by_network.push(pins);
        let edges = group.iter().flat_map(|cycle| {
            cycle
                .points
                .iter()
                .zip(cycle.points.iter().cycle().skip(1))
                .map(|(a, b)| (quantized[a], quantized[b]))
        });
        boolean::even_odd_segments_into(GRID.space(), scratch, edges, &mut result);
        let target = if role == MemberRole::Outer {
            &mut outers
        } else {
            &mut inners
        };
        target.extend(result.drain(..).map(|polygon| Region {
            bounds: polygon.bbox(),
            area: if role == MemberRole::Outer {
                twice_area(&polygon)
            } else {
                0
            },
            boundary: OnceCell::new(),
            polygon,
            network,
        }));
    }

    // Promotion needs a shell to be an orphan of. A relation whose every
    // region is an inner has no fill to cut and emits nothing.
    if outers.is_empty() {
        return Ok(Vec::new());
    }
    outers.sort_by(|a, b| {
        a.area
            .cmp(&b.area)
            .then_with(|| order(&a.polygon, &b.polygon))
    });
    let mut holes: Vec<Vec<_>> = (0..outers.len()).map(|_| Vec::new()).collect();
    let mut components = Vec::new();
    for inner in inners {
        let hosts = assignments(&inner, &outers, scratch, &mut result)?;
        if hosts.is_empty() {
            stats.orphan_inners += 1;
            let mut pins = BasePins::default();
            pins.extend_translated(&pins_by_network[inner.network], 0)?;
            components.push(Component {
                polygon: inner.polygon,
                pins,
            });
        } else if let &[(index, 0, isolated)] = hosts.as_slice() {
            holes[index].push((inner.polygon, inner.network, 0, isolated));
        } else {
            for (index, shift, isolated) in hosts {
                holes[index].push((
                    inner.polygon.translated_x(shift)?,
                    inner.network,
                    shift,
                    isolated,
                ));
            }
        }
    }
    result.clear();
    for (outer, holes) in outers.into_iter().zip(holes) {
        compose_outer(
            outer,
            holes,
            &pins_by_network,
            scratch,
            &mut result,
            &mut components,
        )?;
    }

    components.sort_by(|a, b| order(&a.polygon, &b.polygon));
    Ok(components)
}

fn compose_outer(
    outer: Region,
    holes: Vec<AlignedHole>,
    pins_by_network: &[BasePins],
    scratch: &mut IntEmitScratch,
    result: &mut Vec<BasePolygon>,
    components: &mut Vec<Component>,
) -> Result<(), Unrepresentable> {
    if holes.is_empty() {
        let mut pins = BasePins::default();
        pins.extend_translated(&pins_by_network[outer.network], 0)?;
        components.push(Component {
            polygon: outer.polygon,
            pins,
        });
        return Ok(());
    }
    let isolated = outer.polygon.holes().is_empty()
        && holes
            .iter()
            .all(|(clip, _, _, isolated)| *isolated && clip.holes().is_empty());
    let mut clips = Vec::with_capacity(holes.len());
    let mut sources = vec![(outer.network, 0)];
    for (polygon, network, shift, _) in holes {
        clips.push(polygon);
        sources.push((network, shift));
    }
    if isolated && disjoint_clips(&clips) {
        result.push(boolean::difference_disjoint_holes(
            scratch,
            outer.polygon,
            clips,
        ));
    } else {
        boolean::difference_into(scratch, &outer.polygon, &clips, result);
    }
    for polygon in result.drain(..) {
        let mut pins = BasePins::default();
        for &(network, shift) in &sources {
            pins.extend_translated(&pins_by_network[network], shift)?;
        }
        components.push(Component { polygon, pins });
    }
    Ok(())
}

/// Boundary points provide no containment evidence. Find a vertex or edge
/// midpoint off the shell, then use it to decide containment. For noncrossing
/// OSM rings one such point suffices; scanning every inner vertex against the
/// entire outer would be quadratic in ring size. Repairing intersecting or
/// coincident contours belongs to topology normalization.
///
/// The single sample is deliberate, not an approximation awaiting a full
/// test. For simple noncrossing cycles in this aligned frame a tangential
/// contact leaves the inner on one side, and with overlaps excluded an edge
/// midpoint is off the shell even when every vertex touches it. A pair that
/// crosses, through edge interiors or by alternating at a shared node, has
/// no depth that recovers the intended fill: strict containment would turn
/// a mostly-inside crossing ring into an overlapping outer instead of a
/// hole, which is no better. Such input is outside the stated precondition
/// and gets deterministic but unspecified roles.
fn ring_contains_ring(outer: &[Point], inner: &[Point], shift: f64) -> bool {
    if outer.len() < 3 || inner.len() < 3 {
        return false;
    }
    for (a, b) in inner.iter().zip(inner.iter().cycle().skip(1)) {
        for point in [
            Point::new(a.x + shift, a.y),
            Point::new((a.x + b.x) * 0.5 + shift, (a.y + b.y) * 0.5),
        ] {
            let boundary = outer
                .iter()
                .zip(outer.iter().cycle().skip(1))
                .any(|(c, d)| {
                    let left = (point.x - c.x) * (d.y - c.y);
                    let right = (point.y - c.y) * (d.x - c.x);
                    let tolerance = 8.0 * f64::EPSILON * (left.abs() + right.abs());
                    (left - right).abs() <= tolerance
                        && point.x >= c.x.min(d.x)
                        && point.x <= c.x.max(d.x)
                        && point.y >= c.y.min(d.y)
                        && point.y <= c.y.max(d.y)
                });
            if boundary {
                continue;
            }
            return geometry::polygon::point_in_polygon(&point, outer);
        }
    }
    false
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    fn region(rings: &[Vec<IntPoint>]) -> Region {
        let mut scratch = IntEmitScratch::new();
        let mut out = Vec::new();
        let edges = rings.iter().flat_map(|ring| {
            ring.iter()
                .copied()
                .zip(ring.iter().copied().cycle().skip(1))
        });
        boolean::even_odd_segments_into(GRID.space(), &mut scratch, edges, &mut out);
        assert_eq!(out.len(), 1);
        let polygon = out.pop().expect("one region");
        Region {
            bounds: polygon.bbox(),
            area: twice_area(&polygon),
            boundary: OnceCell::new(),
            polygon,
            network: 0,
        }
    }

    fn pts(points: &[(i32, i32)]) -> Vec<IntPoint> {
        points.iter().map(|&(x, y)| IntPoint::new(x, y)).collect()
    }

    // Two L shapes whose bboxes overlap but whose contours stay apart.
    fn interlocked() -> [Vec<IntPoint>; 2] {
        [
            pts(&[(10, 10), (40, 10), (40, 20), (20, 20), (20, 40), (10, 40)]),
            pts(&[(45, 15), (45, 45), (15, 45), (15, 42), (42, 42), (42, 15)]),
        ]
    }

    #[test]
    fn interlocked_holes_with_overlapping_boxes_cut_directly() {
        let [a, b] = interlocked();
        let clips = [region(&[a]).polygon, region(&[b]).polygon];
        assert!(overlaps(clips[0].bbox(), clips[1].bbox(), 0));
        assert!(disjoint_clips(&clips));
        // The debug build checks the direct cut against Difference.
        let mut scratch = IntEmitScratch::new();
        let host = region(&[square(0, 100)]).polygon;
        let cut = boolean::difference_disjoint_holes(&mut scratch, host, clips.to_vec());
        assert_eq!(cut.holes().len(), 2);
    }

    #[test]
    fn touching_or_nested_holes_are_not_disjoint() {
        let [a, _] = interlocked();
        let touching = pts(&[(40, 15), (60, 15), (60, 30), (40, 30)]);
        let clips = [
            region(std::slice::from_ref(&a)).polygon,
            region(&[touching]).polygon,
        ];
        assert!(!disjoint_clips(&clips));
        let corner = pts(&[(40, 20), (60, 20), (60, 30)]);
        let clips = [region(&[a]).polygon, region(&[corner]).polygon];
        assert!(!disjoint_clips(&clips));
        let clips = [
            region(&[square(10, 50)]).polygon,
            region(&[square(20, 30)]).polygon,
        ];
        assert!(!disjoint_clips(&clips));
        let clips = [
            region(&[square(20, 30)]).polygon,
            region(&[square(10, 50)]).polygon,
        ];
        assert!(!disjoint_clips(&clips));
    }

    fn square(lo: i32, hi: i32) -> Vec<IntPoint> {
        vec![
            IntPoint::new(lo, lo),
            IntPoint::new(hi, lo),
            IntPoint::new(hi, hi),
            IntPoint::new(lo, hi),
        ]
    }

    fn circle(center: i32, radius: f64, n: u32) -> Vec<IntPoint> {
        (0..n)
            .map(|i| {
                let t = std::f64::consts::TAU * f64::from(i) / f64::from(n);
                #[allow(clippy::cast_possible_truncation)]
                IntPoint::new(
                    center + (radius * t.cos()).round() as i32,
                    center + (radius * t.sin()).round() as i32,
                )
            })
            .collect()
    }

    fn certificate(host: &[Vec<IntPoint>]) -> Option<(bool, bool)> {
        let outer = region(host);
        let inner = region(&[circle(50_000, 10_000.0, 100)]);
        assert!(inner.polygon.outer().len() >= SHELL_INDEX_MIN);
        let bounds = inner.bounds;
        contained_shell(&outer, &inner, &OnceCell::new(), bounds, 0)
    }

    #[test]
    fn long_shell_is_certified_inside_a_plain_host() {
        assert_eq!(certificate(&[square(0, 100_000)]), Some((true, true)));
    }

    #[test]
    fn long_shell_around_a_host_hole_is_not_certified() {
        assert_eq!(
            certificate(&[square(0, 100_000), square(49_000, 51_000)]),
            None
        );
    }

    #[test]
    fn long_shell_touching_its_host_is_not_certified() {
        assert_eq!(certificate(&[square(40_000, 100_000)]), None);
    }
}
