//! Rectangle clipping for pyramid descent. The integer fast path reconnects
//! multiple crossings along each cut and assigns clipped holes to their
//! containing outer. Ambiguous cuts fall back to the general overlay.

use super::boolean::intersect_rect_into;
use super::polygon::{Fragment, Polygon, RingRole, into_fragments};
use super::ring::{orient_ring, point_in_contour, signed_area_2x};
use super::space::{Axis, IntRect};
use super::{Contour, IntEmitScratch, IntPoint};
use crate::geometry::polygon::{Area, Area2x};

/// Cut a fragment set against an axis-aligned rect (Spec 4 Landing 3,
/// pulled forward after profiling showed the general boolean dominating the
/// descent). Three tiers per shape:
/// - bbox strictly outside the rect: skip (a boundary touch yields only
///   zero-area geometry, which every downstream consumer drops);
/// - bbox inside the rect: clone, the cut is an identity;
/// - otherwise a snap-rounded integer half-plane chain with multi-crossing
///   reconnection; ambiguous crossing pairs fall back to the in-tree
///   polygon boolean engine.
pub(super) fn intersect_shapes_with_rect(
    scratch: &mut IntEmitScratch,
    shapes: &[Polygon<Fragment>],
    rect: IntRect,
    out: &mut Vec<Polygon<Fragment>>,
) {
    scratch.recycle_batch(out);
    let mut clipped = Vec::new();
    for shape in shapes {
        let bb = shape.bbox();
        if bb.min_x > rect.max_x
            || bb.max_x < rect.min_x
            || bb.min_y > rect.max_y
            || bb.max_y < rect.min_y
        {
            continue;
        }
        if bb.min_x >= rect.min_x
            && bb.max_x <= rect.max_x
            && bb.min_y >= rect.min_y
            && bb.max_y <= rect.max_y
        {
            // Identity tier: the cut is a no-op, so the output is a verbatim
            // copy - built from pooled rings instead of a fresh clone (this
            // is the most-hit tier in the descent, one copy per contained
            // shape per cell).
            out.push(shape.copy_verbatim(scratch.overlay.contour_pool()));
            continue;
        }
        if clip_shape_rect_fast(shape, rect, out) {
            continue;
        }
        intersect_rect_into(scratch, shape, rect, Area::ZERO, &mut clipped);
        let mut converted = into_fragments(clipped);
        out.append(&mut converted);
        clipped = super::polygon::retag_empty(converted);
    }
}

/// Fast rect clip of one shape via four half-plane passes with full
/// multi-crossing reconnection. Returns true when handled (result
/// components, possibly none, appended to `out`); false means the caller
/// must run the exact boolean instead. Holes are clipped independently
/// and re-nested by point-in-contour when the outer splits into multiple
/// components. Hole runs coincident with the outer along a cut line are
/// legal here - emission-time normalization resolves tangencies, exactly
/// as it does for the boolean's output.
fn clip_shape_rect_fast(
    shape: &Polygon<Fragment>,
    rect: IntRect,
    out: &mut Vec<Polygon<Fragment>>,
) -> bool {
    let passes: [(Axis, i32, bool); 4] = [
        (Axis::X, rect.min_x, false),
        (Axis::X, rect.max_x, true),
        (Axis::Y, rect.min_y, false),
        (Axis::Y, rect.max_y, true),
    ];

    let mut outers: Vec<Contour> = vec![shape.outer().clone()];
    for &(axis, bound, keep_le) in &passes {
        let mut next = Vec::with_capacity(outers.len());
        for ring in &outers {
            let Some(parts) = clip_ring_half_plane_multi(ring, axis, bound, keep_le) else {
                return false;
            };
            next.extend(parts);
        }
        outers = next;
        if outers.is_empty() {
            // Outer vanished: holes are subsets of it, the whole shape's
            // intersection is empty. Handled.
            return true;
        }
    }
    // Match the exact clip's zero area floor while still rejecting degenerate
    // rings. Use doubled area so half-unit contours reach the zoom's filter.
    let has_area = |ring: &Contour| signed_area_2x(ring) != Area2x::ZERO;
    outers.retain(has_area);
    if outers.is_empty() {
        return true;
    }

    let mut holes: Vec<Contour> = Vec::new();
    for hole in shape.holes() {
        let mut parts = vec![hole.clone()];
        for &(axis, bound, keep_le) in &passes {
            let mut next = Vec::with_capacity(parts.len());
            for ring in &parts {
                let Some(sub) = clip_ring_half_plane_multi(ring, axis, bound, keep_le) else {
                    return false;
                };
                next.extend(sub);
            }
            parts = next;
            if parts.is_empty() {
                break;
            }
        }
        holes.extend(parts.into_iter().filter(has_area));
    }

    // Enforce role winding (reconnection preserves geometry, not
    // necessarily traversal direction).
    for o in &mut outers {
        orient_ring(o, RingRole::Outer);
    }
    for h in &mut holes {
        orient_ring(h, RingRole::Hole);
    }

    if outers.len() == 1 {
        let outer = outers.pop().expect("one surviving outer");
        let mut component = Polygon::from_clipped_outer(outer, holes.len());
        for hole in holes {
            component.push_clipped_hole(hole);
        }
        out.push(component);
        return true;
    }

    let mut components: Vec<_> = outers
        .into_iter()
        .map(|outer| Polygon::from_clipped_outer(outer, 0))
        .collect();
    'holes: for hole in holes {
        let probe = hole[0];
        for component in &mut components {
            if point_in_contour(probe.x, probe.y, component.outer()) {
                component.push_clipped_hole(hole);
                continue 'holes;
            }
        }
        // A hole not inside any outer: rounding put its probe vertex on
        // or outside every boundary - ambiguous, let the boolean decide.
        return false;
    }
    out.extend(components);
    true
}

/// Half-plane clip of one simple ring with multi-crossing reconnection:
/// kept chains reconnect along the cut line by pairing SORTED crossings -
/// for a simple ring, polygon-interior intervals along the line lie
/// exactly between alternating sorted crossings (Jordan), so adjacent
/// pairs are the bridge segments. Vertices exactly ON the line classify
/// as inside (the crossing then falls exactly on the vertex, which the
/// exact rational crossing reproduces verbatim); a tangency touching the
/// line from outside produces two same-position crossings and is caught
/// by the tie guard. Returns None when the fast path cannot proceed
/// safely: an odd crossing count, two crossings whose snap-rounded line
/// positions collide (pairing ambiguity), or a bridge that fails to join
/// an exit to an entry (non-simple input).
#[allow(clippy::too_many_lines)]
fn clip_ring_half_plane_multi(
    ring: &Contour,
    axis: Axis,
    bound: i32,
    keep_le: bool,
) -> Option<Vec<Contour>> {
    let n = ring.len();
    if n < 3 {
        return Some(Vec::new());
    }
    let coord = |p: IntPoint| match axis {
        Axis::X => p.x,
        Axis::Y => p.y,
    };
    let along = |p: IntPoint| match axis {
        Axis::X => p.y,
        Axis::Y => p.x,
    };
    let inside = |c: i32| if keep_le { c <= bound } else { c >= bound };

    let mut any_in = false;
    let mut any_out = false;
    let mut first_out = None;
    for (i, &p) in ring.iter().enumerate() {
        let c = coord(p);
        if inside(c) {
            any_in = true;
        } else {
            any_out = true;
            if first_out.is_none() {
                first_out = Some(i);
            }
        }
    }
    if !any_out {
        return Some(vec![ring.clone()]);
    }
    if !any_in {
        return Some(Vec::new());
    }
    let start = first_out?;

    // Walk edges from an OUTSIDE vertex so every kept chain is contiguous:
    // entry crossing, kept vertices, exit crossing.
    let mut chains: Vec<Contour> = Vec::new();
    let mut current: Option<Contour> = None;
    for k in 0..n {
        let a = ring[(start + k) % n];
        let b = ring[(start + k + 1) % n];
        let a_in = inside(coord(a));
        let b_in = inside(coord(b));
        if a_in
            && let Some(chain) = current.as_mut()
            && chain.last().copied() != Some(a)
        {
            chain.push(a);
        }
        if a_in != b_in {
            let c = crossing_point(a, b, axis, bound);
            if a_in {
                let mut chain = current.take()?;
                if chain.last().copied() != Some(c) {
                    chain.push(c);
                }
                chains.push(chain);
            } else {
                current = Some(vec![c]);
            }
        }
    }
    if current.is_some() {
        return None;
    }
    if chains.is_empty() {
        return Some(Vec::new());
    }
    // Degenerate chains (entry == exit after rounding) poison pairing.
    if chains.iter().any(|ch| ch.len() < 2) {
        return None;
    }

    // Endpoint list: (position along line, chain index, is_entry).
    let mut endpoints: Vec<(i32, usize, bool)> = Vec::with_capacity(chains.len() * 2);
    for (idx, chain) in chains.iter().enumerate() {
        endpoints.push((along(chain[0]), idx, true));
        endpoints.push((along(chain[chain.len() - 1]), idx, false));
    }
    endpoints.sort_unstable_by_key(|&(pos, _, _)| pos);
    if endpoints.windows(2).any(|w| w[0].0 == w[1].0) {
        return None;
    }

    // Adjacent sorted pairs are bridges; each must join an exit to an
    // entry. entry_partner[chain] = chain whose entry the bridge from
    // this chain's exit reaches.
    let mut exit_to_entry = vec![usize::MAX; chains.len()];
    let (pairs, _) = endpoints.as_chunks::<2>();
    for pair in pairs {
        let (_, i0, entry0) = pair[0];
        let (_, i1, entry1) = pair[1];
        match (entry0, entry1) {
            (true, false) => exit_to_entry[i1] = i0,
            (false, true) => exit_to_entry[i0] = i1,
            _ => return None,
        }
    }
    if exit_to_entry.contains(&usize::MAX) {
        return None;
    }

    let mut visited = vec![false; chains.len()];
    let mut rings_out = Vec::new();
    for start_chain in 0..chains.len() {
        if visited[start_chain] {
            continue;
        }
        let mut ring_out: Contour = Vec::new();
        let mut c = start_chain;
        loop {
            visited[c] = true;
            for &p in &chains[c] {
                if ring_out.last().copied() != Some(p) {
                    ring_out.push(p);
                }
            }
            c = exit_to_entry[c];
            if c == start_chain {
                break;
            }
            if visited[c] {
                return None;
            }
        }
        if ring_out.len() >= 2 && ring_out.first() == ring_out.last() {
            ring_out.pop();
        }
        if ring_out.len() >= 3 {
            rings_out.push(ring_out);
        }
    }
    Some(rings_out)
}

/// Exact rational crossing, rounding the displacement from the endpoint
/// with the smaller clipped-axis coordinate to nearest, ties away from zero.
/// Canonical endpoint order makes shared edges bit-identical even when two
/// rings traverse them oppositely. It is independent of the kept half-plane,
/// so both halves of a partition also retain the same cut coordinate.
fn crossing_point(a: IntPoint, b: IntPoint, axis: Axis, bound: i32) -> IntPoint {
    let forward = match axis {
        Axis::X => a.x < b.x,
        Axis::Y => a.y < b.y,
    };
    let (a, b) = if forward { (a, b) } else { (b, a) };
    match axis {
        Axis::X => {
            let num = (i128::from(b.y) - i128::from(a.y)) * (i128::from(bound) - i128::from(a.x));
            let den = i128::from(b.x) - i128::from(a.x);
            let y = i128::from(a.y) + round_div(num, den);
            IntPoint::new(bound, i32::try_from(y).expect("clip crossing fits i32"))
        }
        Axis::Y => {
            let num = (i128::from(b.x) - i128::from(a.x)) * (i128::from(bound) - i128::from(a.y));
            let den = i128::from(b.y) - i128::from(a.y);
            let x = i128::from(a.x) + round_div(num, den);
            IntPoint::new(i32::try_from(x).expect("clip crossing fits i32"), bound)
        }
    }
}

fn round_div(num: i128, den: i128) -> i128 {
    let (n, d) = if den < 0 { (-num, -den) } else { (num, den) };
    if n >= 0 {
        (n + d / 2) / d
    } else {
        -((-n + d / 2) / d)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{RawPolygonFixture as Shape, RawPolygonFixtures as Shapes};

    #[test]
    fn fast_clip_shared_cut_segment_hole_feeds_next_cut() {
        let raw = vec![
            vec![
                IntPoint::new(0, 0),
                IntPoint::new(12, 0),
                IntPoint::new(12, 12),
                IntPoint::new(0, 12),
            ],
            vec![
                IntPoint::new(2, 2),
                IntPoint::new(2, 10),
                IntPoint::new(10, 10),
                IntPoint::new(10, 2),
            ],
        ];
        let first = IntRect {
            min_x: 4,
            min_y: 0,
            max_x: 12,
            max_y: 12,
        };
        let second = IntRect {
            min_x: 6,
            min_y: 0,
            max_x: 12,
            max_y: 12,
        };
        let mut fragments = Vec::new();
        assert!(super::clip_shape_rect_fast(
            &fragment(&raw),
            first,
            &mut fragments
        ));
        let [cut] = fragments.as_slice() else {
            panic!("single surviving outer")
        };
        let [hole] = cut.holes() else {
            panic!("hole survives until normalization")
        };
        assert_eq!(cut.outer().iter().filter(|p| p.x == 4).count(), 2);
        assert_eq!(hole.iter().filter(|p| p.x == 4).count(), 2);
        let mut scratch = IntEmitScratch::new();
        let mut next = Vec::new();
        super::intersect_shapes_with_rect(&mut scratch, &fragments, second, &mut next);
        let mut exact = Vec::new();
        intersect_rect_into(&mut scratch, &raw, second, Area::ZERO, &mut exact);
        let result: Shapes = next
            .into_iter()
            .flat_map(|p| super::super::boolean::normalize(p.into_storage(), Area::ZERO))
            .collect();
        let exact: Shapes = exact.into_iter().map(Polygon::into_storage).collect();
        assert_eq!(xor_shapes_area(&result, &exact), 0);
    }

    #[test]
    fn fast_clip_single_outer_attaches_holes_without_probe() {
        let raw = vec![
            vec![
                IntPoint::new(0, 0),
                IntPoint::new(12, 0),
                IntPoint::new(12, 12),
                IntPoint::new(0, 12),
            ],
            vec![
                IntPoint::new(4, 2),
                IntPoint::new(4, 10),
                IntPoint::new(10, 10),
                IntPoint::new(10, 2),
            ],
        ];
        let rect = IntRect {
            min_x: 4,
            min_y: 0,
            max_x: 12,
            max_y: 12,
        };
        let mut fragments = Vec::new();
        assert!(super::clip_shape_rect_fast(
            &fragment(&raw),
            rect,
            &mut fragments
        ));
        let [cut] = fragments.as_slice() else {
            panic!("single surviving outer")
        };
        let [hole] = cut.holes() else {
            panic!("hole must attach without probing")
        };
        assert_eq!(hole[0].x, 4);
    }

    fn fragment(input: &Shape) -> Polygon<Fragment> {
        let mut result = Polygon::from_clipped_outer(input[0].clone(), input.len() - 1);
        for hole in &input[1..] {
            result.push_clipped_hole(hole.clone());
        }
        result
    }

    fn clip_shape_rect_fast(input: &Shape, rect: IntRect, out: &mut Shapes) -> bool {
        let mut typed = Vec::new();
        let handled = super::clip_shape_rect_fast(&fragment(input), rect, &mut typed);
        out.extend(typed.into_iter().map(Polygon::into_storage));
        handled
    }

    fn intersect_shapes_with_rect(
        scratch: &mut IntEmitScratch,
        input: &[Shape],
        rect: IntRect,
        out: &mut Shapes,
    ) {
        let typed: Vec<_> = input.iter().map(fragment).collect();
        let mut result = Vec::new();
        super::intersect_shapes_with_rect(scratch, &typed, rect, &mut result);
        out.extend(result.into_iter().map(Polygon::into_storage));
    }

    use super::super::boolean::intersect_rect;
    use super::super::test_support::{shape, xor_shapes_area};
    use super::*;
    use crate::test_support::next_random;

    #[test]
    fn crossings_ignore_edge_direction_on_both_axes() {
        for (a, b, bound) in [
            (IntPoint::new(100, 110), IntPoint::new(102, 109), 101),
            (IntPoint::new(100, 109), IntPoint::new(102, 110), 101),
            (IntPoint::new(-102, -110), IntPoint::new(-100, -109), -101),
            (
                IntPoint::new(i32::MIN, i32::MAX),
                IntPoint::new(i32::MAX, i32::MIN),
                0,
            ),
        ] {
            for axis in [Axis::X, Axis::Y] {
                let (a, b) = match axis {
                    Axis::X => (a, b),
                    Axis::Y => (IntPoint::new(a.y, a.x), IntPoint::new(b.y, b.x)),
                };
                for cut in [a, b] {
                    let bound = match axis {
                        Axis::X => cut.x,
                        Axis::Y => cut.y,
                    };
                    assert_eq!(crossing_point(a, b, axis, bound), cut);
                }
                assert_eq!(
                    crossing_point(a, b, axis, bound),
                    crossing_point(b, a, axis, bound)
                );
            }
        }
    }

    #[test]
    fn clipped_neighbours_keep_identical_shared_edges() {
        // All coordinates fit in one z0 tile. The shared diagonal has a
        // half-integer crossing: endpoint-relative rounding without ordering
        // produced y=110 for one ring and y=109 for its neighbour, opening
        // a triangular gap with positive area in the kept half-plane.
        let a = IntPoint::new(100, 110);
        let b = IntPoint::new(102, 109);
        let neighbours = [
            vec![vec![a, IntPoint::new(100, 100), b]],
            vec![vec![a, b, IntPoint::new(102, 120)]],
        ];
        for keep_left in [false, true] {
            let rect = IntRect {
                min_x: if keep_left { 0 } else { 101 },
                max_x: if keep_left { 101 } else { 4096 },
                min_y: 0,
                max_y: 4096,
            };
            let cut = IntPoint::new(101, 109);
            let endpoint = if keep_left { a } else { b };
            for neighbour in &neighbours {
                let mut out = Vec::new();
                assert!(clip_shape_rect_fast(neighbour, rect, &mut out));
                assert_eq!(out.len(), 1);
                let ring = &out[0][0];
                assert!(ring.iter().enumerate().any(|(i, &p)| {
                    let q = ring[(i + 1) % ring.len()];
                    (p == cut && q == endpoint) || (p == endpoint && q == cut)
                }));
            }
        }
    }

    #[test]
    fn fast_rect_clip_equivalent_to_boolean() {
        // Jagged outer with a hole, clipped against a grid of rects that
        // exercise identity, disjoint, simple-crossing, multi-crossing
        // (fallback), and on-line-vertex (fallback) tiers. The fast path
        // plus fallback must be set-equivalent to the boolean (XOR empty).
        let subject = shape(
            &[
                (100, 100),
                (2100, 140),
                (2500, 900),
                (1900, 1300),
                (2600, 1700),
                (2000, 2500),
                (900, 2100),
                (300, 2600),
                (150, 1500),
                (700, 800),
            ],
            &[&[(1000, 1000), (1000, 1600), (1600, 1600), (1600, 1000)]],
        );
        let mut scratch = IntEmitScratch::new();
        let rects = [
            IntRect {
                min_x: 0,
                min_y: 0,
                max_x: 3000,
                max_y: 3000,
            }, // identity
            IntRect {
                min_x: 5000,
                min_y: 5000,
                max_x: 6000,
                max_y: 6000,
            }, // disjoint
            IntRect {
                min_x: 0,
                min_y: 0,
                max_x: 1200,
                max_y: 3000,
            }, // simple crossing
            IntRect {
                min_x: 800,
                min_y: 700,
                max_x: 2200,
                max_y: 1900,
            }, // cuts hole too
            IntRect {
                min_x: 0,
                min_y: 1400,
                max_x: 3000,
                max_y: 1500,
            }, // thin band, multi-crossing
            IntRect {
                min_x: 100,
                min_y: 0,
                max_x: 2500,
                max_y: 2600,
            }, // on-line vertices
        ];
        // Comb polygon: crosses a horizontal cut line many times, forcing
        // the multi-crossing reconnection to produce multiple components.
        let comb = shape(
            &[
                (101, 101),
                (2901, 101),
                (2901, 2201),
                (2501, 2201),
                (2501, 601),
                (2101, 601),
                (2101, 2201),
                (1701, 2201),
                (1701, 601),
                (1301, 601),
                (1301, 2201),
                (901, 2201),
                (901, 601),
                (501, 601),
                (501, 2201),
                (101, 2201),
            ],
            &[],
        );
        for subject in [&subject, &comb] {
            for rect in rects {
                let mut fast = Vec::new();
                intersect_shapes_with_rect(
                    &mut scratch,
                    std::slice::from_ref(subject),
                    rect,
                    &mut fast,
                );
                let exact = intersect_rect(subject, rect, Area::ZERO);
                // The fast path's snap-rounded crossings can differ from
                // i_overlay's noding by up to one unit ALONG the cut line,
                // so equivalence is up to slivers hugging the rect
                // boundary: total XOR area bounded by one unit times the
                // cut perimeter. Interior geometry is verbatim, so any
                // real divergence blows straight past this budget.
                let perimeter = 2
                    * (u128::try_from(i64::from(rect.max_x) - i64::from(rect.min_x))
                        .expect("rect width positive")
                        + u128::try_from(i64::from(rect.max_y) - i64::from(rect.min_y))
                            .expect("rect height positive"));
                let xor_area = xor_shapes_area(&fast, &exact);
                assert!(
                    xor_area <= perimeter,
                    "fast clip diverges from boolean for {rect:?}: xor area {xor_area} > budget {perimeter}"
                );
            }
        }
    }

    #[test]
    fn fast_rect_clip_keeps_half_unit_outer() {
        assert_fast_clip_triangle(1);
    }

    #[test]
    fn fast_rect_clip_keeps_unit_area_outer() {
        assert_fast_clip_triangle(2);
    }

    fn assert_fast_clip_triangle(height: i32) {
        let rect = IntRect {
            min_x: 0,
            min_y: -1,
            max_x: 8,
            max_y: 8,
        };
        let subject = shape(&[(-1, 0), (1, 0), (-1, 2 * height)], &[]);
        let expected = shape(&[(0, 0), (1, 0), (0, height)], &[]);
        let mut fast = Vec::new();
        assert!(clip_shape_rect_fast(&subject, rect, &mut fast));
        assert_eq!(fast, vec![expected]);
    }

    #[test]
    fn seeded_rectilinear_clips_match_boolean_exactly() {
        let mut state = 0x68ba_ce9d_4071_b735;
        let mut scratch = IntEmitScratch::new();
        let mut exact = Vec::new();
        for _ in 0..128 {
            let mut offset = || i32::try_from(next_random(&mut state) % 12).expect("small offset");
            let x = offset() - 6;
            let y = offset() - 6;
            let stem = 16 + offset();
            let arm = 16 + offset();
            let width = stem + 16 + offset();
            let height = arm + 16 + offset();
            // The half-unit hole sits strictly inside every generated rect.
            let tiny_hole = [(x + 13, y + 13), (x + 13, y + 14), (x + 14, y + 13)];
            let subject = shape(
                &[
                    (x, y),
                    (x + width, y),
                    (x + width, y + arm),
                    (x + stem, y + arm),
                    (x + stem, y + height),
                    (x, y + height),
                ],
                &[&tiny_hole],
            );
            let rect = IntRect {
                min_x: x + 1 + offset(),
                min_y: y + 1 + offset(),
                max_x: x + stem + 1 + offset(),
                max_y: y + arm + 1 + offset(),
            };
            // The cut edges are axis-aligned, so crossings are integral.
            let mut fast = Vec::new();
            assert!(clip_shape_rect_fast(&subject, rect, &mut fast));
            intersect_rect_into(&mut scratch, &subject, rect, Area::ZERO, &mut exact);
            let exact: Shapes = exact.iter().map(|p| p.encoding_rings().to_vec()).collect();
            // XOR true area floors a half-unit difference to zero.
            for clipped in [&exact, &fast] {
                assert_eq!(clipped.len(), 1, "rect {rect:?}");
                assert_eq!(clipped[0].len(), 2, "rect {rect:?}");
                assert_eq!(signed_area_2x(&clipped[0][1]).get(), -1, "rect {rect:?}");
            }
            assert_eq!(xor_shapes_area(&fast, &exact), 0, "rect {rect:?}");
        }
    }
}
