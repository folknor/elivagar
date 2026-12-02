//! Rectangle clipping for pyramid descent. The integer fast path reconnects
//! multiple crossings along each cut and attaches clipped holes to the sole
//! surviving outer, or across several outers where separation is checked.
//! Ambiguous cuts, passes whose rounded crossings the snap certificate
//! cannot clear, and holes whose owner is not certified fall back to the
//! general overlay.

use super::boolean::intersect_rect_into;
use super::frame::SpaceTag;
use super::polygon::Rect;
use super::polygon::{Fragment, Polygon, RingRole, into_fragments};
use super::ring::{orient_ring, point_in_contour, signed_area_2x};
use super::space::{Axis, crossing_point};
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
///
/// Every shape visit lands in exactly one field of `tally`: skip, identity,
/// fast (including a fast cut that leaves nothing), or the reason the fast
/// path refused it. A fallback counts once however many fragments it yields.
///
/// Per-child cost was priced and the byte-preserving rewrites refused
/// (2026-12-02, temporary timers, hotpath `f05282ad`, denmark raw, default
/// block): 12.98M calls, 4.45 thread-s, of which the boolean fallback is
/// 2.20 s, leaving about 2.25 s for skip, identity copies, bbox scans and the
/// fast clip against ~34 s of CPU-saturated geometry work - about 70 ms of a
/// 4.4 s wall if all of it vanished. Refused on that ceiling: sharing the
/// rounded X-pass prefix among siblings (only fast-route siblings, and it
/// must hold the prefix across the first child's subtree), identity copies
/// sharing storage (reopen only on an allocation profile showing copy volume
/// in peak live or retained bytes; pool lifetime changes raised RSS before),
/// cached bounds (bounded by the same 2.25 s), and one shared cut for the
/// ring-cap bisection (rare, and the engine's tie rule depends on segment
/// order, so byte identity is unproven). Reusing a refused shape's overlay
/// work across sibling cuts was priced and refused too (see
/// `intersect_rect_into`). Path-dependent four-pass
/// rounding is not to be frozen into a new shared representation: exact clip
/// state through descent, rounding at emission, is the structural fix and an
/// output change.
pub(super) fn intersect_shapes_with_rect<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    shapes: &[Polygon<Sp, Fragment>],
    rect: Rect<Sp>,
    out: &mut Vec<Polygon<Sp, Fragment>>,
    tally: &mut RectClipTally,
) {
    scratch.recycle_batch(out);
    let mut clipped = Vec::new();
    for shape in shapes {
        let bb = shape.bbox();
        if bb.min_x() > rect.max_x()
            || bb.max_x() < rect.min_x()
            || bb.min_y() > rect.max_y()
            || bb.max_y() < rect.min_y()
        {
            tally.skip += 1;
            continue;
        }
        if bb.min_x() >= rect.min_x()
            && bb.max_x() <= rect.max_x()
            && bb.min_y() >= rect.min_y()
            && bb.max_y() <= rect.max_y()
        {
            // Identity tier: the cut is a no-op, so the output is a verbatim
            // copy - built from pooled rings instead of a fresh clone (this
            // is the most-hit tier in the descent, one copy per contained
            // shape per cell).
            out.push(shape.copy_verbatim(scratch.overlay.contour_pool()));
            tally.identity += 1;
            continue;
        }
        match clip_shape_rect_fast(shape, rect, out) {
            FastClip::Handled => {
                tally.fast += 1;
                continue;
            }
            FastClip::Refused(FastRefusal::Chain) => tally.refused_chain += 1,
            FastClip::Refused(FastRefusal::Snap) => tally.refused_snap += 1,
            FastClip::Refused(FastRefusal::SplitHoles) => tally.refused_split_holes += 1,
        }
        // The route is chosen from this shape alone, so a neighbour sharing
        // an edge may take the other one. The routes round half-unit ties
        // on one rect line differently, and at a corner cut the fast path's
        // later pass works from its first rounded crossing, so later cuts in
        // descent re-round from diverged endpoints and the gap can grow.
        // Exact clip state through descent is the fix, not a shared tie rule:
        // the engine's tie rule depends on its segment order
        // (reference/coordinates.md, "Tile coordinates").
        intersect_rect_into(scratch, shape, rect, Area::ZERO, &mut clipped);
        let mut converted = into_fragments(clipped);
        out.append(&mut converted);
        clipped = super::polygon::retag_empty(converted);
    }
}

/// Route counts of [`intersect_shapes_with_rect`], one per shape visit.
/// Observability only: the sidecar reads them through the producers, and
/// they say which route ran, not what the route cost. A snap refusal is a
/// shape the certificate sent to the boolean; the same shape might have been
/// refused later for another reason had the pass gone through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RectClipTally {
    /// Bbox strictly outside the rect.
    pub skip: u64,
    /// Bbox inside the rect: verbatim copy.
    pub identity: u64,
    /// Clipped by the fast half-plane path.
    pub fast: u64,
    /// Fast path refused by a crossing walk it cannot pair.
    pub refused_chain: u64,
    /// Fast path refused by the snap certificate.
    pub refused_snap: u64,
    /// Fast path refused because several outers kept a hole whose owner
    /// separation could not certify.
    pub refused_split_holes: u64,
}

impl RectClipTally {
    /// Shape visits counted, one per field increment.
    #[cfg(test)]
    pub(crate) fn visits(&self) -> u64 {
        self.skip
            + self.identity
            + self.fast
            + self.refused_chain
            + self.refused_snap
            + self.refused_split_holes
    }
}

impl std::ops::AddAssign for RectClipTally {
    fn add_assign(&mut self, other: Self) {
        self.skip += other.skip;
        self.identity += other.identity;
        self.fast += other.fast;
        self.refused_chain += other.refused_chain;
        self.refused_snap += other.refused_snap;
        self.refused_split_holes += other.refused_split_holes;
    }
}

/// What [`clip_shape_rect_fast`] did with a shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastClip {
    /// Result components, possibly none, were appended.
    Handled,
    /// The caller must run the exact boolean.
    Refused(FastRefusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastRefusal {
    Chain,
    Snap,
    SplitHoles,
}

/// Fast rect clip of one shape via four half-plane passes with full
/// multi-crossing reconnection. Returns true when handled (result
/// components, possibly none, appended to `out`); false means the caller
/// must run the exact boolean instead. Holes are clipped ring by ring and
/// attach to the sole surviving outer; when the outer splits into several
/// components, each hole attaches only where [`separated_owner`] certifies
/// it, and otherwise the exact boolean decides ownership.
/// Hole runs coincident with the outer along a cut line are legal here -
/// emission-time normalization resolves tangencies, exactly as it does for
/// the boolean's output.
///
/// Rounding a crossing moves the edge from the crossing to its kept
/// neighbour, and each ring rounds on its own, so a moved edge can cross a
/// vertex of its own ring (a notch tip), leave a hole outside the snapped
/// shell, or make two split outers overlap. Every pass is therefore
/// certified by [`snap_is_certified`]; an uncertified pass sends the whole
/// shape to the boolean. A certified pass deforms the exact half-plane clip
/// without changing its topology. That certifies rounding, not hole
/// ownership: a hole walk may still lie under several split outers, which
/// [`separated_owner`] checks before any hole is attached across a split.
fn clip_shape_rect_fast<Sp: SpaceTag>(
    shape: &Polygon<Sp, Fragment>,
    rect: Rect<Sp>,
    out: &mut Vec<Polygon<Sp, Fragment>>,
) -> FastClip {
    let passes: [(Axis, i32, bool); 4] = [
        (Axis::X, rect.min_x(), false),
        (Axis::X, rect.max_x(), true),
        (Axis::Y, rect.min_y(), false),
        (Axis::Y, rect.max_y(), true),
    ];

    // Outers and holes go through each pass together, so the snap
    // certificate sees every ring of the shape as an obstacle. Ring order is
    // unchanged by this: each pass maps the outer list and the hole list in
    // order.
    let mut outers: Vec<Contour> = vec![shape.outer().clone()];
    let mut holes: Vec<Contour> = shape.holes().to_vec();
    let mut rings: Vec<Contour> = Vec::new();
    let mut moved: Vec<MovedCrossing> = Vec::new();
    for &(axis, bound, keep_le) in &passes {
        rings.clear();
        moved.clear();
        for ring in &outers {
            if clip_ring_half_plane_multi(ring, axis, bound, keep_le, &mut rings, &mut moved)
                .is_none()
            {
                return FastClip::Refused(FastRefusal::Chain);
            }
        }
        if rings.is_empty() {
            // Outer vanished: holes are subsets of it, the whole shape's
            // intersection is empty. Handled.
            return FastClip::Handled;
        }
        let outer_count = rings.len();
        for ring in &holes {
            if clip_ring_half_plane_multi(ring, axis, bound, keep_le, &mut rings, &mut moved)
                .is_none()
            {
                return FastClip::Refused(FastRefusal::Chain);
            }
        }
        if !moved.is_empty() && !snap_is_certified(&rings, &moved, axis) {
            return FastClip::Refused(FastRefusal::Snap);
        }
        holes = rings.split_off(outer_count);
        outers = std::mem::take(&mut rings);
    }
    // Match the exact clip's zero area floor while still rejecting degenerate
    // rings. Use doubled area so half-unit contours reach the zoom's filter.
    let has_area = |ring: &Contour| signed_area_2x(ring) != Area2x::ZERO;
    outers.retain(has_area);
    if outers.is_empty() {
        return FastClip::Handled;
    }
    holes.retain(has_area);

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
        let mut component = Polygon::from_clipped_outer(shape.space(), outer, holes.len());
        for hole in holes {
            component.push_clipped_hole(hole);
        }
        out.push(component);
        return FastClip::Handled;
    }

    // Several outers and at least one hole. A point probe cannot decide
    // ownership: the certificate preserves the exact clip's topology but
    // proves nothing about which outer a whole hole walk lies under, and a
    // hole of two lobes pinched at a vertex the outers share can sit under
    // two of them. Each hole is instead attached only where checked
    // separation makes the split equivalent to independent sole-outer
    // components; anything else goes to the exact boolean.
    let outer_boxes: Vec<(P, P)> = outers.iter().map(ring_box).collect();
    let mut owner_of = Vec::with_capacity(holes.len());
    for hole in &holes {
        match separated_owner(hole, &outers, &outer_boxes) {
            Some(owner) => owner_of.push(owner),
            None => return FastClip::Refused(FastRefusal::SplitHoles),
        }
    }
    let mut hole_counts = vec![0usize; outers.len()];
    for &owner in &owner_of {
        hole_counts[owner] += 1;
    }
    let mut components: Vec<Polygon<Sp, Fragment>> = outers
        .into_iter()
        .zip(hole_counts)
        .map(|(outer, count)| Polygon::from_clipped_outer(shape.space(), outer, count))
        .collect();
    for (hole, owner) in holes.into_iter().zip(owner_of) {
        components[owner].push_clipped_hole(hole);
    }
    out.extend(components);
    FastClip::Handled
}

/// The outer a clipped hole may be attached to when a cut leaves several
/// outers, or `None` when ownership is not certified.
///
/// When exactly one outer's box meets the hole's box and holds it, that
/// outer is the owner with no point test. Otherwise the owner is the first
/// outer whose box holds the hole's box and whose closed fill holds a hole
/// vertex. Neither is proof of containment; both only select. It is
/// accepted when, for
/// every other outer `B`: the closed traces of the hole and `B` are
/// disjoint, the hole's signed winding at a vertex of `B` is zero, and
/// `B`'s signed winding at a vertex of the hole is zero. The traces are
/// connected, so each winding value holds along the whole opposite trace,
/// and a path from infinity cannot enter a region where both windings are
/// nonzero without crossing one trace where the other winding already is.
/// So the hole cancels no fill of `B` under nonzero, and the components
/// emit exactly as independent sole-outer fragments would; whatever the
/// sole-outer branch risks about a hole's fit in its own outer, this branch
/// risks the same and nothing more.
///
/// Boxes carry most of the work: only an outer whose box holds the hole's
/// box can own it, and an outer whose box misses the hole's box passes all
/// three tests (each test point lies outside the other ring's box).
/// `outer_boxes` are the outers' [`ring_box`]es.
fn separated_owner(hole: &Contour, outers: &[Contour], outer_boxes: &[(P, P)]) -> Option<usize> {
    let hole_box = ring_box(hole);
    let holds = |b: (P, P)| {
        b.0.0 <= hole_box.0.0
            && b.0.1 <= hole_box.0.1
            && b.1.0 >= hole_box.1.0
            && b.1.1 >= hole_box.1.1
    };
    // Fast accept: one outer's box holds the hole's box and every other box
    // misses it, so all three tests pass on boxes alone and the hole sits
    // under that outer as the sole-outer branch assumes of its holes.
    let mut meeting = (0..outers.len()).filter(|&o| boxes_meet(hole_box, outer_boxes[o]));
    if let (Some(o), None) = (meeting.next(), meeting.next())
        && holds(outer_boxes[o])
    {
        return Some(o);
    }
    let candidate =
        |o: usize, p: IntPoint| holds(outer_boxes[o]) && point_in_contour(p.x, p.y, &outers[o]);
    let owner = (0..outers.len())
        .find(|&o| candidate(o, hole[0]))
        .or_else(|| (0..outers.len()).find(|&o| hole[1..].iter().any(|&p| candidate(o, p))))?;
    for (b, other) in outers.iter().enumerate() {
        if b == owner || !boxes_meet(hole_box, outer_boxes[b]) {
            continue;
        }
        if traces_meet(hole, hole_box, other, outer_boxes[b])
            || winding(pt(other[0]), hole) != 0
            || winding(pt(hole[0]), other) != 0
        {
            return None;
        }
    }
    Some(owner)
}

/// Closed intersection of two ring traces, segment by segment, given their
/// [`ring_box`]es.
fn traces_meet(a: &Contour, a_ring_box: (P, P), b: &Contour, b_box: (P, P)) -> bool {
    let (na, nb) = (a.len(), b.len());
    if !boxes_meet(a_ring_box, b_box) {
        return false;
    }
    // Only segments of `b` near `a` can meet it; gather them once.
    let near: Vec<(P, P, (P, P))> = (0..nb)
        .filter_map(|j| {
            let (b0, b1) = (pt(b[j]), pt(b[(j + 1) % nb]));
            let seg_box = points_box(&[b0, b1]);
            boxes_meet(seg_box, a_ring_box).then_some((b0, b1, seg_box))
        })
        .collect();
    if near.is_empty() {
        return false;
    }
    (0..na).any(|i| {
        let (a0, a1) = (pt(a[i]), pt(a[(i + 1) % na]));
        let a_box = points_box(&[a0, a1]);
        boxes_meet(a_box, b_box)
            && near.iter().any(|&(b0, b1, seg_box)| {
                boxes_meet(a_box, seg_box) && segments_meet(a0, a1, b0, b1)
            })
    })
}

/// Signed winding number of `ring` around `p`, which must lie off the
/// ring's trace. Retraced runs cancel.
fn winding(p: P, ring: &Contour) -> i64 {
    let n = ring.len();
    let mut w = 0i64;
    for i in 0..n {
        let a = pt(ring[i]);
        let b = pt(ring[(i + 1) % n]);
        if a.1 <= p.1 {
            if b.1 > p.1 && orient(a, b, p) > 0 {
                w += 1;
            }
        } else if b.1 <= p.1 && orient(a, b, p) < 0 {
            w -= 1;
        }
    }
    w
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
///
/// Output rings are appended to `out`; every crossing that `crossing_point`
/// had to round is recorded in `moved`, indexed into `out`, for the pass
/// certificate.
#[allow(clippy::too_many_lines)]
fn clip_ring_half_plane_multi(
    ring: &Contour,
    axis: Axis,
    bound: i32,
    keep_le: bool,
    out: &mut Vec<Contour>,
    moved: &mut Vec<MovedCrossing>,
) -> Option<()> {
    let n = ring.len();
    if n < 3 {
        return Some(());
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
        out.push(ring.clone());
        return Some(());
    }
    if !any_in {
        return Some(());
    }
    let start = first_out?;

    // Walk edges from an OUTSIDE vertex so every kept chain is contiguous:
    // entry crossing, kept vertices, exit crossing. `rounded` records, per
    // chain, the rounding side of its entry and its exit crossing (zero when
    // the crossing is exact).
    let mut chains: Vec<Contour> = Vec::new();
    let mut rounded: Vec<(i8, i8)> = Vec::new();
    let mut current: Option<(Contour, i8)> = None;
    for k in 0..n {
        let a = ring[(start + k) % n];
        let b = ring[(start + k + 1) % n];
        let a_in = inside(coord(a));
        let b_in = inside(coord(b));
        if a_in
            && let Some((chain, _)) = current.as_mut()
            && chain.last().copied() != Some(a)
        {
            chain.push(a);
        }
        if a_in != b_in {
            // `a` or `b` may be a crossing an earlier pass rounded: the
            // crossing is of this pass's segment, not the source edge, and a
            // rounded point is classified as it stands, so a corner cut can
            // lose a crossing the source edge has.
            let c = crossing_point(a, b, axis, bound);
            let inexact = rounding_side(a, b, c, axis, bound);
            if a_in {
                let (mut chain, entry_rounded) = current.take()?;
                if chain.last().copied() != Some(c) {
                    chain.push(c);
                }
                chains.push(chain);
                rounded.push((entry_rounded, inexact));
            } else {
                current = Some((vec![c], inexact));
            }
        }
    }
    if current.is_some() {
        return None;
    }
    if chains.is_empty() {
        return Some(());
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
    // (index in ring_out, crossing is the chain entry, rounding side) per
    // rounded crossing.
    let mut ring_moves: Vec<(usize, bool, i8)> = Vec::new();
    for start_chain in 0..chains.len() {
        if visited[start_chain] {
            continue;
        }
        let mut ring_out: Contour = Vec::new();
        ring_moves.clear();
        let mut c = start_chain;
        loop {
            visited[c] = true;
            let chain = &chains[c];
            for (k, &p) in chain.iter().enumerate() {
                if ring_out.last().copied() != Some(p) {
                    ring_out.push(p);
                }
                let at = ring_out.len() - 1;
                if k == 0 && rounded[c].0 != 0 {
                    ring_moves.push((at, true, rounded[c].0));
                }
                if k == chain.len() - 1 && rounded[c].1 != 0 {
                    ring_moves.push((at, false, rounded[c].1));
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
        push_reconnected(ring_out, &mut ring_moves, out, moved);
    }
    Some(())
}

/// Close one reconnected ring and append it, with its rounded crossings,
/// to the pass output.
fn push_reconnected(
    mut ring_out: Contour,
    ring_moves: &mut [(usize, bool, i8)],
    out: &mut Vec<Contour>,
    moved: &mut Vec<MovedCrossing>,
) {
    if ring_out.len() >= 2 && ring_out.first() == ring_out.last() {
        let last = ring_out.len() - 1;
        ring_out.pop();
        for (at, _, _) in ring_moves.iter_mut() {
            if *at == last {
                *at = 0;
            }
        }
    }
    if ring_out.len() < 3 {
        return;
    }
    let ring = out.len();
    let len = ring_out.len();
    moved.extend(ring_moves.iter().map(|&(at, entry, side)| {
        // An entry is followed by its kept vertex and preceded by the
        // bridge; an exit is the reverse.
        let prev = (at + len - 1) % len;
        let next = (at + 1) % len;
        if entry {
            MovedCrossing {
                ring,
                at,
                apex: next,
                edge: at,
                bridge: prev,
                side,
            }
        } else {
            MovedCrossing {
                ring,
                at,
                apex: prev,
                edge: prev,
                bridge: at,
                side,
            }
        }
    }));
    out.push(ring_out);
}

/// A crossing that `crossing_point` rounded, inside one pass's output. The
/// ring is an index into that output; `at` and `apex` are vertex indices
/// (the rounded point and its kept neighbour); `edge` and `bridge` are
/// segment indices, segment `j` running from vertex `j` to `j + 1`. `side`
/// is `+1` when the exact crossing lies at a greater position along the cut
/// line than the rounded point, `-1` when at a lesser one.
#[derive(Clone, Copy, Debug)]
struct MovedCrossing {
    ring: usize,
    at: usize,
    apex: usize,
    edge: usize,
    bridge: usize,
    side: i8,
}

/// Where the exact crossing of segment `a`-`b` with the cut line lies
/// relative to its rounded point `c` along the line: `0` when `c` is
/// exact, otherwise the sign of exact minus rounded.
fn rounding_side(a: IntPoint, b: IntPoint, c: IntPoint, axis: Axis, bound: i32) -> i8 {
    // Exact position along the line is `a_along + num / den`; compare it
    // with `c_along` after scaling by `den`, made positive.
    let (a_cut, a_along, b_cut, b_along, c_along) = match axis {
        Axis::X => (a.x, a.y, b.x, b.y, c.y),
        Axis::Y => (a.y, a.x, b.y, b.x, c.x),
    };
    let mut den = i128::from(b_cut) - i128::from(a_cut);
    let mut num =
        (i128::from(b_along) - i128::from(a_along)) * (i128::from(bound) - i128::from(a_cut));
    if den < 0 {
        den = -den;
        num = -num;
    }
    let diff = i128::from(a_along) * den + num - i128::from(c_along) * den;
    match diff.signum() {
        0 => 0,
        1 => 1,
        _ => -1,
    }
}

type P = (i64, i64);

/// A grid point in doubled coordinates, so half-unit offsets stay integer.
fn pt(p: IntPoint) -> P {
    (2 * i64::from(p.x), 2 * i64::from(p.y))
}

fn orient(a: P, b: P, c: P) -> i128 {
    i128::from(b.0 - a.0) * i128::from(c.1 - a.1) - i128::from(b.1 - a.1) * i128::from(c.0 - a.0)
}

/// Certificate for one pass of independently rounded crossings.
///
/// Rounding a crossing `c` to `c'` (at most half a unit along the cut
/// line) moves the edge `(c, v)` to its kept neighbour `v` onto `(c', v)`
/// and slides the incident bridge endpoint along the line. That sweep stays
/// inside the triangle `(c, c', v)`. `c` lies within half a unit of `c'`
/// on the side the rounding recorded, so that triangle lies inside
/// `T = hull(c', c' + side / 2, v)` (offset along the line), exact in
/// doubled integer coordinates. The pass output
/// is the exact half-plane clip deformed locally inside these triangles, so
/// it keeps the exact clip's topology - no new crossing, no hole moved
/// through its shell, no overlap between outers - when:
///
/// - every two triangles are disjoint as closed sets, except that two
///   sharing the apex `v` with disjoint base intervals are accepted (rays
///   from `v` to disjoint intervals of the line meet only at `v`);
/// - no segment of any output ring meets a triangle, other than the moved
///   edge and its own bridge (by occurrence, not by position), and segments
///   ending at `v` whose other end lies strictly outside the triangle's
///   closed cone at `v`, and segments lying on the cut line that cover the
///   whole closed base (see [`on_line_covering_base`]).
///
/// Every other test is closed, so touching refuses. A covering on-line
/// segment can itself be another crossing's bridge; its moving endpoints
/// have bases disjoint from the covered one (the triangle-pair test), so it
/// covers the base throughout the slide. Rounding is the only thing
/// certified here: the on-line-vertex rule can still emit weakly simple
/// rings that retrace a passed cut line, and a later perpendicular cut
/// through such a run hits the crossing tie guard.
fn snap_is_certified(rings: &[Contour], moved: &[MovedCrossing], axis: Axis) -> bool {
    let along_offset = |p: P, d: i64| match axis {
        Axis::X => (p.0, p.1 + d),
        Axis::Y => (p.0 + d, p.1),
    };
    let tris: Vec<[P; 3]> = moved
        .iter()
        .map(|m| {
            // Doubled coordinates: the exact crossing lies within one doubled
            // unit of `c'`, on the side `m.side` names.
            let c = pt(rings[m.ring][m.at]);
            let (lo, hi) = if m.side > 0 { (0, 1) } else { (-1, 0) };
            [
                along_offset(c, lo),
                along_offset(c, hi),
                pt(rings[m.ring][m.apex]),
            ]
        })
        .collect();
    for i in 0..tris.len() {
        for j in i + 1..tris.len() {
            let (a, b) = (tris[i], tris[j]);
            if a[2] == b[2] {
                let (a_lo, a_hi) = base_interval(a, axis);
                let (b_lo, b_hi) = base_interval(b, axis);
                if a_hi < b_lo || b_hi < a_lo {
                    continue;
                }
                return false;
            }
            if triangles_meet(a, b) {
                return false;
            }
        }
    }
    let ring_boxes: Vec<(P, P)> = rings.iter().map(ring_box).collect();
    for (m, tri) in moved.iter().zip(&tris) {
        let tri_box = points_box(tri);
        let apex = tri[2];
        for (r, ring) in rings.iter().enumerate() {
            if !boxes_meet(ring_boxes[r], tri_box) {
                continue;
            }
            let len = ring.len();
            for j in 0..len {
                if r == m.ring && (j == m.edge || j == m.bridge) {
                    continue;
                }
                let s0 = pt(ring[j]);
                let s1 = pt(ring[(j + 1) % len]);
                if !boxes_meet(points_box(&[s0, s1]), tri_box) {
                    continue;
                }
                let far = if s0 == apex {
                    Some(s1)
                } else if s1 == apex {
                    Some(s0)
                } else {
                    None
                };
                let hit = match far {
                    Some(w) => w != apex && in_closed_cone(apex, tri[0], tri[1], w),
                    None => segment_meets_triangle(s0, s1, *tri),
                };
                if hit && !on_line_covering_base(s0, s1, *tri, axis) {
                    return false;
                }
            }
        }
    }
    true
}

/// True when segment `s0`-`s1` lies on the cut line and covers the
/// triangle's whole closed base. The apex lies strictly off the line (a
/// kept neighbour on the line would have made the crossing exact), so such
/// a segment meets the triangle in the base alone: the rounded point and
/// the exact crossing both lie on it, so the contact slides along the cut
/// line without passing any off-line attachment (a shared run can shrink
/// to a point at a retrace tip, which weak simplicity allows). This is the
/// common case of a hole cut by the line, whose crossings sit on the
/// outer's bridge; before this exemption it sent about 97 percent of the
/// refused ocean passes of a computed denmark run to the boolean. A
/// segment covering only part of the base still refuses, since the slide
/// could carry the contact past its end.
fn on_line_covering_base(s0: P, s1: P, tri: [P; 3], axis: Axis) -> bool {
    let (line, s0_line, s1_line, s0_along, s1_along, lo, hi) = match axis {
        Axis::X => (tri[0].0, s0.0, s1.0, s0.1, s1.1, tri[0].1, tri[1].1),
        Axis::Y => (tri[0].1, s0.1, s1.1, s0.0, s1.0, tri[0].0, tri[1].0),
    };
    s0_line == line
        && s1_line == line
        && s0_along.min(s1_along) <= lo
        && s0_along.max(s1_along) >= hi
}

fn base_interval(t: [P; 3], axis: Axis) -> (i64, i64) {
    match axis {
        Axis::X => (t[0].1, t[1].1),
        Axis::Y => (t[0].0, t[1].0),
    }
}

fn points_box(ps: &[P]) -> (P, P) {
    let mut lo = ps[0];
    let mut hi = ps[0];
    for &p in &ps[1..] {
        lo = (lo.0.min(p.0), lo.1.min(p.1));
        hi = (hi.0.max(p.0), hi.1.max(p.1));
    }
    (lo, hi)
}

fn ring_box(ring: &Contour) -> (P, P) {
    let points: Vec<P> = ring.iter().map(|&p| pt(p)).collect();
    points_box(&points)
}

fn boxes_meet(a: (P, P), b: (P, P)) -> bool {
    a.0.0 <= b.1.0 && b.0.0 <= a.1.0 && a.0.1 <= b.1.1 && b.0.1 <= a.1.1
}

/// `w` lies in the closed cone at `v` spanned by the rays to `p1` and `p2`
/// (`v` off the line through them, so the cone is narrower than a half
/// plane).
fn in_closed_cone(v: P, p1: P, p2: P, w: P) -> bool {
    let s = orient(v, p1, p2).signum();
    orient(v, p1, w).signum() * s >= 0 && orient(v, w, p2).signum() * s >= 0
}

fn point_in_closed_triangle(p: P, t: [P; 3]) -> bool {
    let d0 = orient(t[0], t[1], p).signum();
    let d1 = orient(t[1], t[2], p).signum();
    let d2 = orient(t[2], t[0], p).signum();
    let has_neg = d0 < 0 || d1 < 0 || d2 < 0;
    let has_pos = d0 > 0 || d1 > 0 || d2 > 0;
    !(has_neg && has_pos)
}

fn on_closed_segment(a: P, b: P, p: P) -> bool {
    orient(a, b, p) == 0
        && p.0 >= a.0.min(b.0)
        && p.0 <= a.0.max(b.0)
        && p.1 >= a.1.min(b.1)
        && p.1 <= a.1.max(b.1)
}

fn segments_meet(a: P, b: P, c: P, d: P) -> bool {
    let o1 = orient(a, b, c).signum();
    let o2 = orient(a, b, d).signum();
    let o3 = orient(c, d, a).signum();
    let o4 = orient(c, d, b).signum();
    if o1 * o2 < 0 && o3 * o4 < 0 {
        return true;
    }
    on_closed_segment(a, b, c)
        || on_closed_segment(a, b, d)
        || on_closed_segment(c, d, a)
        || on_closed_segment(c, d, b)
}

fn segment_meets_triangle(a: P, b: P, t: [P; 3]) -> bool {
    point_in_closed_triangle(a, t)
        || point_in_closed_triangle(b, t)
        || (0..3).any(|k| segments_meet(a, b, t[k], t[(k + 1) % 3]))
}

/// Closed intersection of two triangles by separating axes on their edges.
fn triangles_meet(a: [P; 3], b: [P; 3]) -> bool {
    let separated = |s: [P; 3], o: [P; 3]| {
        (0..3).any(|k| {
            let (p, q, r) = (s[k], s[(k + 1) % 3], s[(k + 2) % 3]);
            let side = orient(p, q, r).signum();
            side != 0 && o.iter().all(|&x| orient(p, q, x).signum() * side < 0)
        })
    };
    !(separated(a, b) || separated(b, a))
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
        let first = Rect::new(GRID.space(), 4, 0, 12, 12);
        let second = Rect::new(GRID.space(), 6, 0, 12, 12);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), first, &mut fragments),
            FastClip::Handled
        );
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
        let mut tally = RectClipTally::default();
        super::intersect_shapes_with_rect(&mut scratch, &fragments, second, &mut next, &mut tally);
        assert_eq!(tally.visits(), 1);
        let mut exact = Vec::new();
        intersect_rect_into(
            &mut scratch,
            &fragment(&raw),
            second,
            Area::ZERO,
            &mut exact,
        );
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
        let rect = Rect::new(GRID.space(), 4, 0, 12, 12);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Handled
        );
        let [cut] = fragments.as_slice() else {
            panic!("single surviving outer")
        };
        let [hole] = cut.holes() else {
            panic!("hole must attach without probing")
        };
        assert_eq!(hole[0].x, 4);
    }

    /// Snapping the two inner edges at x = 0 makes the two surviving arms
    /// overlap near x = 27, where the hole's first vertex is strictly inside
    /// both. The snap certificate refuses the pass before ownership is
    /// asked, with or without the hole.
    #[test]
    fn fast_clip_defers_hole_ownership_when_outer_splits() {
        let raw = vec![
            vec![
                IntPoint::new(-25, -40),
                IntPoint::new(53, -40),
                IntPoint::new(53, 25),
                IntPoint::new(-19, 19),
                IntPoint::new(-15, 22),
                IntPoint::new(28, 23),
                IntPoint::new(30, 24),
                IntPoint::new(30, 40),
                IntPoint::new(-25, 40),
            ],
            vec![
                IntPoint::new(27, 23),
                IntPoint::new(28, 27),
                IntPoint::new(28, 24),
            ],
        ];
        let rect = Rect::new(GRID.space(), 0, -100, 100, 100);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Refused(FastRefusal::Snap)
        );
        assert!(fragments.is_empty());
        // Without the hole the two snapped arms still overlap, so the snap
        // certificate refuses the hole-free cut as well.
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw[..1].to_vec()), rect, &mut fragments),
            FastClip::Refused(FastRefusal::Snap)
        );
        assert!(fragments.is_empty());
    }

    /// Every crossing here is integral: the U splits into two arms and a
    /// hole survives in the right one, separated from the left. The hole
    /// attaches to its arm and the result matches the exact boolean.
    #[test]
    fn fast_clip_attaches_separated_hole_when_outer_splits() {
        let raw = vec![
            vec![
                IntPoint::new(-10, 0),
                IntPoint::new(30, 0),
                IntPoint::new(30, 30),
                IntPoint::new(20, 30),
                IntPoint::new(20, 10),
                IntPoint::new(-10, 10),
                IntPoint::new(-10, 20),
                IntPoint::new(10, 20),
                IntPoint::new(10, 30),
                IntPoint::new(-20, 30),
                IntPoint::new(-20, 0),
            ],
            vec![
                IntPoint::new(22, 20),
                IntPoint::new(22, 25),
                IntPoint::new(28, 25),
                IntPoint::new(28, 20),
            ],
        ];
        let rect = Rect::new(GRID.space(), 0, -100, 100, 100);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Handled
        );
        let [first, second] = fragments.as_slice() else {
            panic!("two arms")
        };
        let holed: Vec<_> = [first, second]
            .into_iter()
            .filter(|c| !c.holes().is_empty())
            .collect();
        let [arm] = holed.as_slice() else {
            panic!("exactly one arm owns the hole")
        };
        assert!(arm.outer().iter().all(|p| p.x >= 20 || p.x == 0));
        assert!(arm.outer().iter().any(|p| p.x == 30));
        let mut scratch = IntEmitScratch::new();
        let mut exact = Vec::new();
        intersect_rect_into(&mut scratch, &fragment(&raw), rect, Area::ZERO, &mut exact);
        let result: Shapes = fragments
            .into_iter()
            .flat_map(|p| super::super::boolean::normalize(p.into_storage(), Area::ZERO))
            .collect();
        let exact: Shapes = exact.into_iter().map(Polygon::into_storage).collect();
        assert_eq!(xor_shapes_area(&result, &exact), 0);
    }

    /// A hole of two lobes pinched at a vertex both split outers pass
    /// through lies under both; no single owner is right, so the cut goes
    /// to the boolean.
    #[test]
    fn fast_clip_refuses_hole_touching_two_split_outers() {
        let raw = vec![
            vec![
                IntPoint::new(-4, -6),
                IntPoint::new(4, -6),
                IntPoint::new(4, 0),
                IntPoint::new(-2, -3),
                IntPoint::new(-2, 3),
                IntPoint::new(4, 0),
                IntPoint::new(4, 6),
                IntPoint::new(-4, 6),
            ],
            vec![
                IntPoint::new(4, 0),
                IntPoint::new(2, 3),
                IntPoint::new(3, 2),
                IntPoint::new(4, 0),
                IntPoint::new(3, -2),
                IntPoint::new(2, -3),
            ],
        ];
        let rect = Rect::new(GRID.space(), 0, -7, 5, 7);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Refused(FastRefusal::SplitHoles)
        );
        assert!(fragments.is_empty());
    }

    /// Signed winding: a foreign outer fully inside a hole, or a hole fully
    /// inside a foreign outer, refuses even with disjoint traces.
    #[test]
    fn separated_owner_checks_both_windings() {
        let square = |x0: i32, y0: i32, x1: i32, y1: i32| {
            vec![
                IntPoint::new(x0, y0),
                IntPoint::new(x1, y0),
                IntPoint::new(x1, y1),
                IntPoint::new(x0, y1),
            ]
        };
        let owner = |hole: &Contour, outers: &[Contour]| {
            let boxes: Vec<_> = outers.iter().map(super::ring_box).collect();
            super::separated_owner(hole, outers, &boxes)
        };
        let a = square(0, 0, 10, 10);
        let b = square(20, 0, 30, 10);
        let hole = square(2, 2, 6, 6);
        assert_eq!(owner(&hole, &[a.clone(), b.clone()]), Some(0));
        assert_eq!(owner(&hole, &[b.clone(), a.clone()]), Some(1));
        // Owner by selection is the first outer holding a hole vertex; a
        // second outer around the hole fails the reciprocal winding.
        let around = square(-5, -5, 15, 15);
        assert_eq!(owner(&hole, &[a.clone(), around]), None);
        // A foreign outer inside the hole fails the hole's winding.
        let inner = square(3, 3, 4, 4);
        assert_eq!(owner(&hole, &[a, inner]), None);
    }

    /// The lower edge's crossing at y = -10/7 rounds to -1, and the moved
    /// edge to (20, -18) passes above the uncut hole vertex (7, -7), which
    /// would leave a wedge of the hole outside the snapped shell.
    #[test]
    fn fast_clip_refuses_snap_that_moves_shell_past_hole() {
        let raw = vec![
            vec![
                IntPoint::new(-15, 11),
                IntPoint::new(20, -18),
                IntPoint::new(20, 20),
                IntPoint::new(-15, 20),
            ],
            vec![
                IntPoint::new(7, -7),
                IntPoint::new(8, -4),
                IntPoint::new(8, -6),
            ],
        ];
        let rect = Rect::new(GRID.space(), 0, -100, 100, 100);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Refused(FastRefusal::Snap)
        );
        assert!(fragments.is_empty());
    }

    /// The upper crossing at y = 4/11 rounds to 0, and the moved edge to
    /// (10, 4) passes under the notch tip (2, 1): one ring self-crosses.
    #[test]
    fn fast_clip_refuses_snap_that_crosses_own_ring() {
        let raw = vec![vec![
            IntPoint::new(-1, -4),
            IntPoint::new(1, -4),
            IntPoint::new(2, 1),
            IntPoint::new(3, -4),
            IntPoint::new(10, -4),
            IntPoint::new(10, 4),
            IntPoint::new(-1, 0),
        ]];
        let rect = Rect::new(GRID.space(), 0, -5, 11, 5);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Refused(FastRefusal::Snap)
        );
        assert!(fragments.is_empty());
    }

    /// A rounded crossing far from every other ring passes the certificate
    /// and keeps the fast path.
    #[test]
    fn fast_clip_keeps_certified_rounding() {
        let raw = vec![
            vec![
                IntPoint::new(-10, 0),
                IntPoint::new(40, 0),
                IntPoint::new(40, 40),
                IntPoint::new(-10, 33),
            ],
            vec![
                IntPoint::new(20, 10),
                IntPoint::new(20, 20),
                IntPoint::new(30, 20),
                IntPoint::new(30, 10),
            ],
        ];
        let rect = Rect::new(GRID.space(), 0, -100, 100, 100);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Handled
        );
        let [cut] = fragments.as_slice() else {
            panic!("single surviving outer")
        };
        assert_eq!(cut.holes().len(), 1);
    }

    /// A hole cut by the line rounds its upper crossing (exact y = 1/2) to
    /// y = 1, onto the outer's bridge along x = 0. The bridge covers the
    /// whole one-sided base, so the pass is certified; a perpendicular cut
    /// through the half-unit extension of the hole's run is certified too.
    #[test]
    fn fast_clip_certifies_hole_crossing_on_outer_bridge() {
        let raw = vec![
            vec![
                IntPoint::new(-2, -6),
                IntPoint::new(4, 0),
                IntPoint::new(-2, 6),
            ],
            vec![
                IntPoint::new(-1, -4),
                IntPoint::new(-1, -1),
                IntPoint::new(1, 2),
            ],
        ];
        let rect = Rect::new(GRID.space(), 0, -100, 100, 100);
        let mut fragments = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(&fragment(&raw), rect, &mut fragments),
            FastClip::Handled
        );
        let [cut] = fragments.as_slice() else {
            panic!("single surviving outer")
        };
        let [hole] = cut.holes() else {
            panic!("hole survives")
        };
        assert!(hole.contains(&IntPoint::new(0, 1)));
        let upper = Rect::new(GRID.space(), 0, 1, 100, 100);
        let mut next = Vec::new();
        assert_eq!(
            super::clip_shape_rect_fast(cut, upper, &mut next),
            FastClip::Handled
        );
        let [upper_cut] = next.as_slice() else {
            panic!("single surviving outer")
        };
        assert_eq!(upper_cut.holes().len(), 1);
    }

    fn fragment(input: &Shape) -> Polygon<Base<0>, Fragment> {
        fragment_fixture(GRID.space(), input.clone())
    }

    fn clip_shape_rect_fast(input: &Shape, rect: Rect<Base<0>>, out: &mut Shapes) -> bool {
        let mut typed = Vec::new();
        let handled =
            super::clip_shape_rect_fast(&fragment(input), rect, &mut typed) == FastClip::Handled;
        out.extend(typed.into_iter().map(Polygon::into_storage));
        handled
    }

    fn intersect_shapes_with_rect(
        scratch: &mut IntEmitScratch,
        input: &[Shape],
        rect: Rect<Base<0>>,
        out: &mut Shapes,
    ) {
        let typed: Vec<_> = input.iter().map(fragment).collect();
        let mut result = Vec::new();
        super::intersect_shapes_with_rect(
            scratch,
            &typed,
            rect,
            &mut result,
            &mut RectClipTally::default(),
        );
        out.extend(result.into_iter().map(Polygon::into_storage));
    }

    use super::super::boolean::intersect_rect;
    use super::super::test_support::{shape, xor_shapes_area};
    use super::super::{
        frame::{Base, grid::Grid},
        test_support::fragment_fixture,
    };
    use super::*;
    use crate::test_support::next_random;

    const GRID: Grid<0> = Grid::new();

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
            let rect = Rect::new(
                GRID.space(),
                if keep_left { 0 } else { 101 },
                0,
                if keep_left { 101 } else { 4096 },
                4096,
            );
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
            Rect::new(GRID.space(), 0, 0, 3000, 3000),       // identity
            Rect::new(GRID.space(), 5000, 5000, 6000, 6000), // disjoint
            Rect::new(GRID.space(), 0, 0, 1200, 3000),       // simple crossing
            Rect::new(GRID.space(), 800, 700, 2200, 1900),   // cuts hole too
            Rect::new(GRID.space(), 0, 1400, 3000, 1500),    // thin band, multi-crossing
            Rect::new(GRID.space(), 100, 0, 2500, 2600),     // on-line vertices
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
                    * (u128::try_from(i64::from(rect.max_x()) - i64::from(rect.min_x()))
                        .expect("rect width positive")
                        + u128::try_from(i64::from(rect.max_y()) - i64::from(rect.min_y()))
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
        let rect = Rect::new(GRID.space(), 0, -1, 8, 8);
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
            let rect = Rect::new(
                GRID.space(),
                x + 1 + offset(),
                y + 1 + offset(),
                x + stem + 1 + offset(),
                y + arm + 1 + offset(),
            );
            // The cut edges are axis-aligned, so crossings are integral.
            let mut fast = Vec::new();
            assert!(clip_shape_rect_fast(&subject, rect, &mut fast));
            intersect_rect_into(
                &mut scratch,
                &fragment(&subject),
                rect,
                Area::ZERO,
                &mut exact,
            );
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
