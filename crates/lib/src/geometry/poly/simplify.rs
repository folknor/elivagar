//! Integer polygon simplification and tile-window edge thinning.
//!
//! Douglas-Peucker chooses anchors by coordinate and distance, so rotating
//! a ring's starting point does not change the choice for a simple ring.
//! It simplifies the two chains between the anchors while preserving pins.
//! Visvalingam-Whyatt and window thinning provide the other reduction steps.

#[cfg(test)]
use super::IntEmitScratch;
#[cfg(test)]
use super::RawPolygonFixture as Shape;
use super::polygon::{
    ContourPool, Draft, Fragment, Pinned, PinnedRef, PinnedRings, Polygon, RingRole,
};
use super::pyramid::PyramidParams;
use super::ring::{
    PinnedRing, PinnedRingMut, orient_ring, push_nonduplicate, remove_closing_duplicate,
    ring_is_valid,
};
use super::space::{
    PyramidCell, TILE_BUFFER_I32, TILE_EXTENT_I32, cell_tile_size_base, grid_shift,
};
use super::{Contour, IntPoint};
use crate::geometry::polygon::{self, Area2x, ExtentUnits, WINDOW_DP_TOL};
use crate::ocean::OCEAN_VW_AREA_2X;
use rustc_hash::FxHashSet;
use std::{cmp::Reverse, collections::BinaryHeap};

#[derive(Default)]
pub(super) struct VwScratch {
    work: Contour,
    pin_flags: Vec<bool>,
    prev: Vec<u32>,
    next: Vec<u32>,
    alive: Vec<bool>,
    heap: BinaryHeap<Reverse<VwEntry>>,
    seq: Vec<u32>,
    out: Contour,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct VwEntry {
    area2x: Area2x,
    x: i32,
    y: i32,
    generation: u32,
    idx: u32,
}

pub(super) fn vw_area_threshold(dp_tol: ExtentUnits) -> Area2x {
    if dp_tol.get() <= 0 {
        Area2x::ZERO
    } else {
        OCEAN_VW_AREA_2X
    }
}

/// Reusable temporaries for `simplify_shape_dp`. The DP simplifier ran at
/// ~10M calls per denmark build with ~11 heap allocations per contour
/// (ring clone, pin flags, two chains, two chain-flag vecs, two keep vecs,
/// two DP stacks, output) - 10.7 GB of churn, the largest exclusive
/// allocation sink in the 2026-07-09 profile. All of them live here now,
/// cleared per call, warm after the first contour. Output is written back
/// into the input contour's own allocation.
#[derive(Default)]
pub(super) struct DpScratch {
    ring: Contour,
    pin_flags: Vec<bool>,
    chain_a: Contour,
    chain_b: Contour,
    pins_a: Vec<bool>,
    pins_b: Vec<bool>,
    keep_a: Vec<bool>,
    keep_b: Vec<bool>,
    stack: Vec<(usize, usize)>,
    out: Contour,
}

#[hotpath::measure]
pub(super) fn simplify_pinned_dp<'m>(
    shape: Pinned<'m, Draft>,
    tol: ExtentUnits,
    pool: &mut ContourPool,
    dp: &mut DpScratch,
) -> Option<Pinned<'m, Draft>> {
    if tol.get() <= 0 {
        return Some(shape);
    }
    shape.compact(pool, |role, ring| {
        ring.simplify(|points, flags| {
            simplify_contour_dp_in_place(points, tol, Some(flags), role, dp)
        })
    })
}

#[hotpath::measure]
pub(super) fn simplify_pinned_vw<'m>(
    shape: Pinned<'m, Draft>,
    threshold: Area2x,
    pool: &mut ContourPool,
    vw: &mut VwScratch,
) -> Option<Pinned<'m, Draft>> {
    if threshold <= Area2x::ZERO {
        return Some(shape);
    }
    shape.compact(pool, |role, ring| {
        ring.simplify(|points, flags| {
            simplify_contour_vw_in_place(points, threshold, Some(flags), role, vw)
        })
    })
}

#[cfg(test)]
fn simplify_shape_dp(
    scratch: &mut IntEmitScratch,
    shape: &mut Shape,
    tol: ExtentUnits,
    pins: Option<&mut PinnedRings>,
) {
    let Some(polygon) = Polygon::from_legacy(std::mem::take(shape)) else {
        return;
    };
    let pool = scratch.overlay.contour_pool();
    let result = if let Some(pins) = pins {
        simplify_pinned_dp(pins.pair_fixture(polygon), tol, pool, &mut scratch.dp)
            .map(Pinned::unpin)
    } else if tol.get() <= 0 {
        Some(polygon)
    } else {
        polygon.compact(pool, |role, ring| {
            simplify_contour_dp_in_place(ring, tol, None, role, &mut scratch.dp)
        })
    };
    *shape = result.map_or_else(Vec::new, Polygon::into_storage);
}

#[cfg(test)]
fn simplify_shape_vw(
    scratch: &mut IntEmitScratch,
    shape: &mut Shape,
    threshold: Area2x,
    pins: Option<&mut PinnedRings>,
) {
    let Some(polygon) = Polygon::from_legacy(std::mem::take(shape)) else {
        return;
    };
    let pool = scratch.overlay.contour_pool();
    let result = if let Some(pins) = pins {
        simplify_pinned_vw(pins.pair_fixture(polygon), threshold, pool, &mut scratch.vw)
            .map(Pinned::unpin)
    } else if threshold <= Area2x::ZERO {
        Some(polygon)
    } else {
        polygon.compact(pool, |role, ring| {
            simplify_contour_vw_in_place(ring, threshold, None, role, &mut scratch.vw)
        })
    };
    *shape = result.map_or_else(Vec::new, Polygon::into_storage);
}

fn simplify_contour_vw_in_place(
    contour: &mut Contour,
    threshold: Area2x,
    pins: Option<&[bool]>,
    role: RingRole,
    vw: &mut VwScratch,
) -> bool {
    vw.work.clear();
    vw.work.extend_from_slice(contour);
    vw.pin_flags.clear();
    if let Some(p) = pins {
        PinnedRing::new(contour, p);
        vw.pin_flags.extend_from_slice(p);
    } else {
        vw.pin_flags.resize(contour.len(), false);
    }
    {
        let mut paired = PinnedRingMut::new(&mut vw.work, &mut vw.pin_flags);
        paired.remove_closing_duplicate();
    }
    let n = vw.work.len();
    if n <= 3 {
        if !ring_is_valid(&vw.work) {
            return false;
        }
        contour.clear();
        contour.extend_from_slice(&vw.work);
        orient_ring(contour, role);
        return true;
    }
    vw.prev.clear();
    vw.next.clear();
    vw.alive.clear();
    vw.seq.clear();
    vw.heap.clear();
    vw.prev
        .extend((0..n).map(|i| u32::try_from((i + n - 1) % n).expect("ring index fits u32")));
    vw.next
        .extend((0..n).map(|i| u32::try_from((i + 1) % n).expect("ring index fits u32")));
    vw.alive.resize(n, true);
    vw.seq.resize(n, 0);
    for i in 0..n {
        vw_refresh(i, vw);
    }
    let mut live = n;
    while live > 3 {
        let Some(Reverse(entry)) = vw.heap.pop() else {
            break;
        };
        let idx = entry.idx as usize;
        if !vw.alive[idx] || vw.seq[idx] != entry.generation {
            continue;
        }
        if entry.area2x.meets(threshold) {
            break;
        }
        let left = usize::try_from(vw.prev[idx]).expect("ring index fits usize");
        let right = usize::try_from(vw.next[idx]).expect("ring index fits usize");
        vw.alive[idx] = false;
        vw.next[left] = u32::try_from(right).expect("ring index fits u32");
        vw.prev[right] = u32::try_from(left).expect("ring index fits u32");
        live -= 1;
        vw_refresh(left, vw);
        vw_refresh(right, vw);
    }
    let Some(start) = (0..n)
        .filter(|&i| vw.alive[i])
        .min_by_key(|&i| (vw.work[i].x, vw.work[i].y))
    else {
        return false;
    };
    vw.out.clear();
    let mut i = start;
    loop {
        push_nonduplicate(&mut vw.out, vw.work[i]);
        i = usize::try_from(vw.next[i]).expect("ring index fits usize");
        if i == start {
            break;
        }
    }
    remove_closing_duplicate(&mut vw.out);
    if !ring_is_valid(&vw.out) {
        return false;
    }
    contour.clear();
    contour.extend_from_slice(&vw.out);
    orient_ring(contour, role);
    true
}

fn vw_refresh(i: usize, vw: &mut VwScratch) {
    if !vw.alive[i] || vw.pin_flags[i] {
        return;
    }
    let a = vw.work[vw.prev[i] as usize];
    let b = vw.work[i];
    let c = vw.work[vw.next[i] as usize];
    let cross = polygon::triangle_area_2x_from_deltas(
        i128::from(b.x - a.x),
        i128::from(b.y - a.y),
        i128::from(c.x - a.x),
        i128::from(c.y - a.y),
    )
    .magnitude();
    vw.seq[i] = vw.seq[i].wrapping_add(1);
    vw.heap.push(Reverse(VwEntry {
        area2x: cross,
        x: b.x,
        y: b.y,
        generation: vw.seq[i],
        idx: u32::try_from(i).expect("ring index fits u32"),
    }));
}

fn simplify_contour_dp_in_place(
    contour: &mut Contour,
    tol: ExtentUnits,
    pins: Option<&[bool]>,
    role: RingRole,
    dp: &mut DpScratch,
) -> bool {
    dp.ring.clear();
    dp.ring.extend_from_slice(contour);
    dp.pin_flags.clear();
    if let Some(p) = pins {
        dp.pin_flags
            .extend_from_slice(PinnedRing::new(contour, p).flags());
    } else {
        dp.pin_flags.resize(contour.len(), false);
    }
    {
        let mut paired = PinnedRingMut::new(&mut dp.ring, &mut dp.pin_flags);
        paired.remove_closing_duplicate();
    }
    if dp.ring.len() <= 3 {
        if !ring_is_valid(&dp.ring) {
            return false;
        }
        contour.clear();
        contour.extend_from_slice(&dp.ring);
        orient_ring(contour, role);
        return true;
    }

    let a0 = anchor_min_lex(&dp.ring);
    let Some(a1) = anchor_farthest(&dp.ring, a0) else {
        return false;
    };
    if a0 == a1 {
        return false;
    }

    collect_chain_into(&dp.ring, a0, a1, &mut dp.chain_a);
    collect_chain_into(&dp.ring, a1, a0, &mut dp.chain_b);
    let paired = PinnedRing::new(&dp.ring, &dp.pin_flags);
    collect_chain_flags_into(&paired, a0, a1, &mut dp.pins_a);
    collect_chain_flags_into(&paired, a1, a0, &mut dp.pins_b);
    dp_keep_into(&dp.chain_a, tol, &dp.pins_a, &mut dp.keep_a, &mut dp.stack);
    dp_keep_into(&dp.chain_b, tol, &dp.pins_b, &mut dp.keep_b, &mut dp.stack);

    dp.out.clear();
    for (idx, &keep) in dp.keep_a.iter().enumerate() {
        if keep {
            push_nonduplicate(&mut dp.out, dp.chain_a[idx]);
        }
    }
    for (idx, &keep) in dp.keep_b.iter().enumerate() {
        if idx == 0 || idx + 1 == dp.keep_b.len() {
            continue;
        }
        if keep {
            push_nonduplicate(&mut dp.out, dp.chain_b[idx]);
        }
    }
    remove_closing_duplicate(&mut dp.out);
    if !ring_is_valid(&dp.out) {
        return false;
    }
    contour.clear();
    contour.extend_from_slice(&dp.out);
    orient_ring(contour, role);
    true
}

fn anchor_min_lex(ring: &Contour) -> usize {
    ring.iter()
        .enumerate()
        .min_by_key(|(_, p)| (p.x, p.y))
        .map(|(idx, _)| idx)
        .expect("ring is nonempty")
}

fn anchor_farthest(ring: &Contour, a0: usize) -> Option<usize> {
    let origin = ring[a0];
    ring.iter()
        .enumerate()
        .filter(|(idx, _)| *idx != a0)
        .max_by_key(|(_, p)| (distance_sq(origin, **p), p.x, p.y))
        .map(|(idx, _)| idx)
}

fn distance_sq(a: IntPoint, b: IntPoint) -> i128 {
    let dx = i128::from(b.x) - i128::from(a.x);
    let dy = i128::from(b.y) - i128::from(a.y);
    dx * dx + dy * dy
}

fn collect_chain_into(ring: &Contour, start: usize, end: usize, chain: &mut Contour) {
    chain.clear();
    let mut idx = start;
    loop {
        chain.push(ring[idx]);
        if idx == end {
            break;
        }
        idx = (idx + 1) % ring.len();
    }
}

fn collect_chain_flags_into(
    ring: &PinnedRing<'_>,
    start: usize,
    end: usize,
    chain: &mut Vec<bool>,
) {
    chain.clear();
    let mut idx = start;
    loop {
        chain.push(ring.flags[idx]);
        if idx == end {
            break;
        }
        idx = (idx + 1) % ring.points.len();
    }
}

fn dp_keep_into(
    chain: &Contour,
    tol: ExtentUnits,
    pins: &[bool],
    keep: &mut Vec<bool>,
    stack: &mut Vec<(usize, usize)>,
) {
    assert_eq!(chain.len(), pins.len(), "DP chain pin count mismatch");
    keep.clear();
    keep.resize(chain.len(), false);
    if chain.is_empty() {
        return;
    }
    keep[0] = true;
    keep[chain.len() - 1] = true;
    for (idx, &pinned) in pins.iter().enumerate() {
        if pinned {
            keep[idx] = true;
        }
    }

    let tol = tol.get();
    let tol_sq = i128::from(tol) * i128::from(tol);
    stack.clear();
    stack.push((0_usize, chain.len() - 1));
    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        if let Some(idx) = keep[start + 1..end].iter().position(|&k| k) {
            let pin_idx = start + 1 + idx;
            stack.push((start, pin_idx));
            stack.push((pin_idx, end));
            continue;
        }
        let Some((idx, num, den)) = farthest_from_segment(chain, start, end) else {
            continue;
        };
        let keep_point = if den == 0 {
            num > tol_sq
        } else {
            num > tol_sq * den
        };
        if keep_point {
            keep[idx] = true;
            stack.push((start, idx));
            stack.push((idx, end));
        }
    }
}

fn farthest_from_segment(chain: &Contour, start: usize, end: usize) -> Option<(usize, i128, i128)> {
    let a = chain[start];
    let b = chain[end];
    let dx = i128::from(b.x) - i128::from(a.x);
    let dy = i128::from(b.y) - i128::from(a.y);
    let den = dx * dx + dy * dy;
    let mut best: Option<(usize, i128, i32, i32)> = None;

    for (idx, &p) in chain.iter().enumerate().take(end).skip(start + 1) {
        let num = if den == 0 {
            distance_sq(a, p)
        } else {
            let px = i128::from(p.x) - i128::from(a.x);
            let py = i128::from(p.y) - i128::from(a.y);
            let cross = px * dy - py * dx;
            cross * cross
        };
        if best.is_none_or(|(_, best_num, best_x, best_y)| {
            num > best_num || (num == best_num && (p.x, p.y) > (best_x, best_y))
        }) {
            best = Some((idx, num, p.x, p.y));
        }
    }

    best.map(|(idx, num, _, _)| (idx, num, den))
}

/// Second simplification pass over a zoom-scale shape at WINDOW_DP_TOL.
/// Source junctions, supplied in zoom coordinates, and the endpoints of
/// maximal in-window vertex runs stay pinned. The window is the 128-unit
/// buffer of the cell's tile edge lines. Run endpoints include the cut
/// vertices on clip lines, so fragment bounds survive while unpinned run
/// interiors thin to WINDOW_DP_TOL fidelity.
///
/// Window membership uses the rounded coordinates. `build_edge_flags` checks
/// the initial edge strips in base coordinates. With a two-bit downshift, x=513
/// rounds to 128: outside the base strip of width 512, inside this strip.
/// Sharing a post-rescale window would change first-pass pins, not just
/// remove duplicate arithmetic. Preserve this distinction unless changing
/// polygon output and rotating the durable ocean artifact is intended.
pub(super) fn thin_window_runs(
    shape_z: Polygon<Draft>,
    cell: PyramidCell,
    source_pins_z: Option<&FxHashSet<(i32, i32)>>,
    flags_buf: &mut PinnedRings,
    pool: &mut ContourPool,
    dp: &mut DpScratch,
) -> Option<Polygon<Draft>> {
    let left = i64::from(cell.tx) * i64::from(TILE_EXTENT_I32);
    let right = (i64::from(cell.tx) + 1) * i64::from(TILE_EXTENT_I32);
    let top = i64::from(cell.ty) * i64::from(TILE_EXTENT_I32);
    let bottom = (i64::from(cell.ty) + 1) * i64::from(TILE_EXTENT_I32);
    let buffer = i64::from(TILE_BUFFER_I32);

    let mut any_window = false;
    let pinned = Pinned::fill(shape_z, flags_buf, |_, ring, flags| {
        let n = ring.len();
        let in_window = |p: IntPoint| {
            near_line(i64::from(p.x), left, buffer)
                || near_line(i64::from(p.x), right, buffer)
                || near_line(i64::from(p.y), top, buffer)
                || near_line(i64::from(p.y), bottom, buffer)
        };
        if let Some(pins) = source_pins_z {
            flags.extend(ring.iter().map(|p| pins.contains(&(p.x, p.y))));
        } else {
            flags.resize(n, false);
        }
        for i in 0..n {
            if !in_window(ring[i]) {
                continue;
            }
            any_window = true;
            let prev = ring[if i == 0 { n - 1 } else { i - 1 }];
            let next = ring[if i + 1 < n { i + 1 } else { 0 }];
            if !in_window(prev) || !in_window(next) {
                flags[i] = true;
            }
        }
    });
    if any_window {
        simplify_pinned_dp(pinned, WINDOW_DP_TOL, pool, dp).map(Pinned::unpin)
    } else {
        Some(pinned.unpin())
    }
}

// Classify before rescale, retaining source junctions and segment crossings.
// Do not replace this with the rounded window in `thin_window_runs`: at
// maxz=2, z=0, tx=ty=0, (513, 8192) is outside every base edge strip but
// rounds to (128, 2048), inside the left zoom-space strip. Both points fit
// within that one tile. Rescale carries these flags forward (OR-ing flags
// on collapsed vertices); rounding must not silently introduce new pins.
pub(super) fn build_edge_flags<'a>(
    shape: &'a Polygon<Fragment>,
    params: &PyramidParams<'_>,
    cell: PyramidCell,
    out: &'a mut PinnedRings,
) -> PinnedRef<'a, Fragment> {
    let tile_size = cell_tile_size_base(params.zooms.grid(), cell.z);
    let buffer = i64::from(TILE_BUFFER_I32) << grid_shift(params.zooms.grid(), cell.z);
    let left = i64::from(cell.tx) * tile_size;
    let right = i64::from(cell.tx + 1) * tile_size;
    let top = i64::from(cell.ty) * tile_size;
    let bottom = i64::from(cell.ty + 1) * tile_size;
    out.fill_for(shape, |_, ring, flags| {
        for p in ring {
            let junction = params.pins.is_some_and(|pins| pins.contains(&(p.x, p.y)));
            let edge_window = near_line(i64::from(p.x), left, buffer)
                || near_line(i64::from(p.x), right, buffer)
                || near_line(i64::from(p.y), top, buffer)
                || near_line(i64::from(p.y), bottom, buffer);
            flags.push(junction || edge_window);
        }
        if ring.len() >= 2 {
            for i in 0..ring.len() {
                let j = if i + 1 < ring.len() { i + 1 } else { 0 };
                if segment_crosses_line(i64::from(ring[i].x), i64::from(ring[j].x), left)
                    || segment_crosses_line(i64::from(ring[i].x), i64::from(ring[j].x), right)
                    || segment_crosses_line(i64::from(ring[i].y), i64::from(ring[j].y), top)
                    || segment_crosses_line(i64::from(ring[i].y), i64::from(ring[j].y), bottom)
                {
                    flags[i] = true;
                    flags[j] = true;
                }
            }
        }
    })
}

fn near_line(v: i64, line: i64, buffer: i64) -> bool {
    (v - line).abs() <= buffer
}

fn segment_crosses_line(a: i64, b: i64, line: i64) -> bool {
    a.min(b) <= line && a.max(b) >= line && a != b
}

#[cfg(test)]
mod tests {
    use super::super::boolean::intersect_shapes_into;
    use super::super::ring::signed_area_2x;
    use super::super::test_support::p;
    use super::*;
    use crate::ocean::OCEAN_DP_TOL_PX;

    fn tol(value: i64) -> ExtentUnits {
        ExtentUnits::new(value)
    }

    fn area2x(value: i128) -> Area2x {
        Area2x::new(value)
    }

    fn sorted_points(ring: &Contour) -> Vec<(i32, i32)> {
        let mut pts: Vec<(i32, i32)> = ring.iter().map(|p| (p.x, p.y)).collect();
        pts.sort_unstable();
        pts
    }

    const WINDOW_CELL: PyramidCell = PyramidCell { z: 0, tx: 0, ty: 0 };
    const INTERIOR_JUNCTION: IntPoint = IntPoint { x: 512, y: 1023 };

    fn window_thinning_fixture() -> Shape {
        vec![vec![
            p(64, 256),
            p(128, 256), // Collinear window-run endpoint.
            p(1024, 256),
            p(1024, 1024),
            INTERIOR_JUNCTION, // One unit off the edge, outside the window.
            p(64, 1024),
            p(65, 640), // Unpinned detail inside the window run.
        ]]
    }

    fn thin_window_fixture(shape: &Shape, pins: Option<&FxHashSet<(i32, i32)>>) -> Shape {
        let mut pool = ContourPool::default();
        let shape = Polygon::copy_from_view(shape, &mut pool);
        thin_window_runs(
            shape,
            WINDOW_CELL,
            pins,
            &mut PinnedRings::default(),
            &mut pool,
            &mut DpScratch::default(),
        )
        .expect("window shape survives")
        .into_storage()
    }

    #[test]
    fn thin_window_runs_keeps_an_interior_source_junction_and_run_endpoints() {
        let shape = window_thinning_fixture();
        let pins = [(INTERIOR_JUNCTION.x, INTERIOR_JUNCTION.y)]
            .into_iter()
            .collect::<FxHashSet<_>>();

        let shape = thin_window_fixture(&shape, Some(&pins));

        let mut expected = window_thinning_fixture();
        expected[0].truncate(6);
        assert_eq!(shape, expected);
    }

    #[test]
    fn thin_window_runs_without_source_pins_keeps_the_existing_output() {
        let shape = window_thinning_fixture();

        let shape = thin_window_fixture(&shape, None);

        assert_eq!(
            shape,
            vec![vec![
                p(64, 256),
                p(128, 256),
                p(1024, 256),
                p(1024, 1024),
                p(64, 1024),
            ]]
        );
    }

    #[test]
    fn simplifiers_preserve_a_pin_on_the_closing_duplicate() {
        let target = p(50, 1);
        let original = vec![vec![
            target,
            p(100, 0),
            p(100, 100),
            p(0, 100),
            p(0, 0),
            target,
        ]];
        for use_vw in [false, true] {
            let mut shape = original.clone();
            let mut pins = PinnedRings::default();
            pins.fill_for_shape(&shape, |_, ring, flags| {
                flags.resize(ring.len(), false);
                *flags.last_mut().expect("closed ring has a last vertex") = true;
            });
            let mut scratch = IntEmitScratch::new();
            if use_vw {
                simplify_shape_vw(&mut scratch, &mut shape, area2x(256), Some(&mut pins));
            } else {
                simplify_shape_dp(&mut scratch, &mut shape, tol(16), Some(&mut pins));
            }
            assert!(
                shape[0].contains(&target),
                "closing vertex pin lost (VW={use_vw})"
            );
        }
    }

    #[test]
    fn simplifiers_drop_pinned_holes_when_original_outer_collapses() {
        // Both rings are valid and the hole is contained. Only its vertices
        // are pinned, so an aggressive DP can destroy the enclosing outer.
        let shape = vec![
            vec![p(0, 0), p(100, 0), p(100, 100), p(0, 100)],
            vec![p(20, 20), p(20, 80), p(80, 80), p(80, 20)],
        ];
        let mut flags = PinnedRings::default();
        flags.fill_for_shape(&shape, |idx, ring, pins| {
            pins.resize(ring.len(), idx == 1);
        });
        let mut scratch = IntEmitScratch::new();
        let mut dp = shape.clone();
        simplify_shape_dp(&mut scratch, &mut dp, tol(1000), Some(&mut flags));
        assert!(dp.is_empty());

        // VW has a three-vertex floor, so use a degenerate original outer
        // to exercise its existing whole-shape rejection policy.
        let mut vw = shape;
        vw[0] = vec![p(0, 0), p(1, 0), p(2, 0)];
        let mut vw_flags = PinnedRings::default();
        vw_flags.fill_for_shape(&vw, |idx, ring, pins| {
            pins.resize(ring.len(), idx == 1);
        });
        simplify_shape_vw(&mut scratch, &mut vw, area2x(16), Some(&mut vw_flags));
        assert!(vw.is_empty());
    }

    #[test]
    fn simplify_shape_dp_rotation_invariance() {
        let ring = vec![p(0, 0), p(40, 0), p(40, 2), p(40, 40), p(0, 40), p(0, 2)];
        let mut shape_a = vec![ring.clone()];
        let mut rotated = ring[3..].to_vec();
        rotated.extend_from_slice(&ring[..3]);
        let mut shape_b = vec![rotated];
        let mut scratch = IntEmitScratch::new();
        simplify_shape_dp(&mut scratch, &mut shape_a, tol(16), None);
        simplify_shape_dp(&mut scratch, &mut shape_b, tol(16), None);
        assert_eq!(sorted_points(&shape_a[0]), sorted_points(&shape_b[0]));
    }

    #[test]
    fn simplify_shape_dp_staircase_collapses_at_tol_16() {
        let mut ring = Vec::new();
        ring.push(p(0, 0));
        for i in 1..40 {
            ring.push(p(i, if i % 2 == 0 { 0 } else { 1 }));
        }
        ring.extend([p(40, 20), p(0, 20)]);
        let mut shape = vec![ring];
        simplify_shape_dp(&mut IntEmitScratch::new(), &mut shape, tol(16), None);
        assert_eq!(shape[0].len(), 4);
    }

    #[test]
    fn simplify_shape_dp_old_ring_seam_not_privileged() {
        let ring = vec![p(0, 0), p(1, 8), p(2, 0), p(40, 0), p(40, 40), p(0, 40)];
        let mut shape = vec![ring];
        simplify_shape_dp(&mut IntEmitScratch::new(), &mut shape, tol(16), None);
        assert!(!shape[0].contains(&p(1, 8)));
    }

    #[test]
    fn simplify_shape_vw_rotation_invariance() {
        let ring = vec![p(0, 0), p(40, 0), p(40, 2), p(40, 40), p(0, 40), p(0, 2)];
        let mut a = vec![ring.clone()];
        let mut b = vec![ring[3..].to_vec()];
        b[0].extend_from_slice(&ring[..3]);
        let mut scratch = IntEmitScratch::new();
        simplify_shape_vw(&mut scratch, &mut a, area2x(256), None);
        simplify_shape_vw(&mut scratch, &mut b, area2x(256), None);
        assert_eq!(sorted_points(&a[0]), sorted_points(&b[0]));
    }

    #[test]
    fn simplify_shape_vw_keeps_pinned_vertices_under_aggressive_threshold() {
        let target = p(50, 1);
        let ring = vec![
            p(0, 0),
            p(25, 0),
            target,
            p(75, 0),
            p(100, 0),
            p(100, 100),
            p(0, 100),
        ];
        let mut plain = vec![ring.clone()];
        let mut pinned = vec![ring];
        let mut flags = PinnedRings::default();
        flags.fill_for_shape(&pinned, |_idx, ring, pins| {
            pins.resize(ring.len(), false);
            pins[2] = true;
        });
        let mut scratch = IntEmitScratch::new();
        simplify_shape_vw(&mut scratch, &mut plain, area2x(10_000), None);
        simplify_shape_vw(&mut scratch, &mut pinned, area2x(10_000), Some(&mut flags));
        assert!(!plain[0].contains(&target));
        assert!(pinned[0].contains(&target));
    }

    #[test]
    fn simplify_shape_vw_ring_floor_keeps_triangle() {
        let mut shape = vec![vec![p(0, 0), p(1, 0), p(100, 0), p(0, 100)]];
        simplify_shape_vw(&mut IntEmitScratch::new(), &mut shape, area2x(10_000), None);
        assert_eq!(shape[0].len(), 3);
    }

    #[test]
    fn simplify_shape_vw_drops_shape_when_outer_dies() {
        let mut shape = vec![
            vec![p(0, 0), p(1, 0), p(2, 0)],
            vec![p(10, 10), p(20, 10), p(20, 20), p(10, 20)],
        ];
        simplify_shape_vw(&mut IntEmitScratch::new(), &mut shape, area2x(16), None);
        assert!(shape.is_empty());
    }

    #[test]
    fn simplify_shape_vw_threshold_zero_is_verbatim() {
        let mut shape = vec![vec![p(5, 0), p(0, 0), p(0, 5), p(5, 5), p(5, 0)]];
        let original = shape.clone();
        simplify_shape_vw(&mut IntEmitScratch::new(), &mut shape, Area2x::ZERO, None);
        assert_eq!(shape, original);
    }

    /// One-sided coverage lost when `result` is used in place of `source`:
    /// `area(source) - area(source INTERSECT result)`, in 2x-pixel^2 units.
    fn one_sided_lost(source: &Contour, result: &Shape) -> i128 {
        let src_area = signed_area_2x(source).magnitude().get();
        if result.is_empty() {
            return src_area;
        }
        let source_shape = vec![source.clone()];
        let mut scratch = IntEmitScratch::new();
        let mut inter = Vec::new();
        intersect_shapes_into(&mut scratch, &source_shape, result, &mut inter);
        let inter_area: i128 = inter
            .iter()
            .map(|s| {
                s.rings()
                    .map(|(role, r)| {
                        if role == RingRole::Outer {
                            signed_area_2x(r).magnitude().get()
                        } else {
                            -signed_area_2x(r).magnitude().get()
                        }
                    })
                    .sum::<i128>()
            })
            .sum();
        (src_area - inter_area).max(0)
    }

    #[test]
    fn simplify_shape_vw_preserves_coverage_on_thin_fjord() {
        // A long, thin water finger: DP at tol 16 bounds only perpendicular
        // deviation, so the two near-coincident long sides flatten into a
        // chord and the whole feature is dropped, losing all its coverage.
        // VW bounds triangle area instead, so the finger's corner triangles
        // (base 400, height 2 -> area_2x 800) clear the 256 threshold and it
        // survives. This is the exact property the whole fix turns on.
        let fjord = vec![p(0, 0), p(400, 0), p(400, 2), p(0, 2)];

        let mut vw_shape = vec![fjord.clone()];
        simplify_shape_vw(
            &mut IntEmitScratch::new(),
            &mut vw_shape,
            OCEAN_VW_AREA_2X,
            None,
        );
        let vw_lost = one_sided_lost(&fjord, &vw_shape);

        let mut dp_shape = vec![fjord.clone()];
        simplify_shape_dp(
            &mut IntEmitScratch::new(),
            &mut dp_shape,
            tol(OCEAN_DP_TOL_PX),
            None,
        );
        let dp_lost = one_sided_lost(&fjord, &dp_shape);

        assert!(vw_lost <= 8, "VW lost {vw_lost} of the thin finger");
        assert!(
            dp_lost > 100 * vw_lost.max(1),
            "DP lost {dp_lost}, VW lost {vw_lost}; VW should preserve coverage"
        );
    }

    #[test]
    fn pin_aware_dp_keeps_pinned_vertices_under_aggressive_tolerance() {
        let target = p(50, 1);
        let mut plain = vec![vec![
            p(0, 0),
            p(25, 0),
            target,
            p(75, 0),
            p(100, 0),
            p(100, 100),
            p(0, 100),
        ]];
        let mut pinned = plain.clone();
        let mut flags = PinnedRings::default();
        flags.fill_for_shape(&pinned, |_idx, ring, pins| {
            pins.resize(ring.len(), false);
            pins[2] = true;
        });
        let mut scratch = IntEmitScratch::new();
        simplify_shape_dp(&mut scratch, &mut plain, tol(16), None);
        simplify_shape_dp(&mut scratch, &mut pinned, tol(16), Some(&mut flags));
        assert!(!plain[0].contains(&target));
        assert!(pinned[0].contains(&target));
    }
}
