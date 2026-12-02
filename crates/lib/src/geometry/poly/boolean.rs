//! NonZero polygon normalization and intersection through the in-tree
//! overlay engine. Normalization uses its Subject operation (Simplify).

use super::frame::{Space, SpaceTag, Unplaced};
use super::polygon::Rect;
use super::polygon::{Draft, Extracted, Normalized, Polygon, PolygonView, RingRole, retag_empty};
use super::ring::{clean_contour_in_place, orient_ring, ring_is_valid, true_area};
use super::{Contour, IntEmitScratch, IntPoint};
#[cfg(test)]
use super::{RawPolygonFixture as Shape, RawPolygonFixtures as Shapes};
use crate::geometry::overlay::{BoolRule, ShapeType};
use crate::geometry::polygon::Area;

fn begin_output<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) -> Vec<Polygon<Unplaced, Extracted>> {
    scratch.recycle_batch(out);
    retag_empty(std::mem::take(out))
}

pub(super) fn clean_ring(role: RingRole, ring: &mut Contour, min_area: Area) -> bool {
    clean_contour_in_place(ring);
    if !ring_is_valid(ring) || !true_area(ring).meets(min_area) {
        return false;
    }
    orient_ring(ring, role);
    true
}

fn finish_output<Sp: SpaceTag>(
    space: Space<Sp>,
    scratch: &mut IntEmitScratch,
    raw: Vec<Polygon<Unplaced, Extracted>>,
    min_area: Area,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    let pool = scratch.overlay.contour_pool();
    *out = raw
        .into_iter()
        .filter_map(|polygon| {
            Polygon::clean(space, polygon, pool, |role, ring| {
                clean_ring(role, ring, min_area)
            })
        })
        .collect();
}

#[cfg(test)]
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn normalize(shape: Shape, min_area: Area) -> Shapes {
    let mut scratch = IntEmitScratch::new();
    let mut out = Vec::new();
    normalize_legacy_into(
        super::frame::grid::Grid::<0>::new().space(),
        &mut scratch,
        shape,
        min_area,
        &mut out,
    );
    out.into_iter().map(Polygon::into_storage).collect()
}

#[cfg(test)]
pub(super) fn normalize_legacy_into<Sp: SpaceTag>(
    space: Space<Sp>,
    scratch: &mut IntEmitScratch,
    shape: Shape,
    min_area: Area,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    if let Some(polygon) = super::test_support::fixture(space, shape) {
        normalize_into(scratch, polygon, min_area, out);
    } else {
        scratch.recycle_batch(out);
    }
}

/// NonZero Subject normalization of one draft.
///
/// Only the singleton outer the port calls perfect and correctly wound
/// leaves here with the normal-form certificate, which lets a terminal
/// identity zoom skip normalizing it again (`frame::cell::emit_cell`). A
/// reversed or rebuilt result stays uncertified: a rebuilt ring is a fixed
/// point only up to rotation and hole order, and the reverse-only route
/// would need a three-way port verdict for about 3 percent of single-contour
/// calls (denmark, 2026-12-02).
///
/// Retained topology with exact classifiers in front of this call was weighed
/// and refused. On denmark locations (2026-12-02) 99.4 percent of calls are
/// single contours and 96.5 percent of those take the perfect path, whose
/// check is the validator any classifier would have to beat; the July
/// exact-classifier pricing on norway came out 24.9 s net negative
/// (`reference/performance.md`, E1b). Multi-contour calls are 69K, 1.1 s
/// summed. Below z14 the cell runs DP first, so any skip there needs
/// post-simplification validation of changed chords, containment and
/// traversal, which is the same work. Reopen only on a priced mechanism
/// for that validation.
#[hotpath::measure]
pub(crate) fn normalize_into<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    shape: Polygon<Sp, Draft>,
    min_area: Area,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    let space = shape.space();
    let mut raw = begin_output(scratch, out);
    scratch.overlay.min_output_area = min_area;
    if shape.holes().is_empty() {
        // The port fast path omits its threshold filter. Both paths below
        // re-check through Area::meets, preserving that deliberate handoff.
        if scratch
            .overlay
            .simplify_contour_into(shape.outer(), &mut raw)
        {
            scratch.recycle_polygon(shape);
            finish_output(space, scratch, raw, min_area, out);
            return;
        }
        *out = retag_empty(raw);
        if let Some(clean) =
            Polygon::clean_perfect_singleton(shape, scratch.overlay.contour_pool(), |role, ring| {
                clean_ring(role, ring, min_area)
            })
        {
            out.push(clean);
        }
        return;
    }

    scratch.overlay.clear();
    for (_, ring) in shape.rings() {
        scratch.overlay.add_contour(ring, ShapeType::Subject);
    }
    scratch.recycle_polygon(shape);
    scratch.overlay.overlay_nested(BoolRule::Subject, &mut raw);
    finish_output(space, scratch, raw, min_area, out);
}

/// Normalize pieces in stored ring order using their original winding.
pub(crate) fn normalize_pieces_into<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    pieces: &[impl PolygonView<Sp>],
    min_area: Area,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    let Some(first) = pieces.first() else {
        scratch.recycle_batch(out);
        return;
    };
    let space = first.space();
    let mut raw = begin_output(scratch, out);
    scratch.overlay.min_output_area = min_area;
    scratch.overlay.clear();
    for (_, contour) in pieces.iter().flat_map(PolygonView::rings) {
        scratch.overlay.add_contour(contour, ShapeType::Subject);
    }
    scratch.overlay.overlay_nested(BoolRule::Subject, &mut raw);
    finish_output(space, scratch, raw, min_area, out);
}

#[cfg(test)]
pub(super) fn intersect_rect<Sp: SpaceTag>(
    shape: &Shape,
    rect: Rect<Sp>,
    min_area: Area,
) -> Shapes {
    let mut scratch = IntEmitScratch::new();
    let mut out = Vec::new();
    if let Some(shape) = super::test_support::fixture(rect.space(), shape.clone()) {
        intersect_rect_into(&mut scratch, &shape, rect, min_area, &mut out);
    }
    out.into_iter().map(Polygon::into_storage).collect()
}

/// Intersects one shape with one rect through the overlay, re-uploading the
/// whole subject on every call.
///
/// Reusing a subject across the sibling cuts of one parent batch (pyramid
/// fallbacks, where each child that refuses the same shape uploads it again)
/// was priced and refused, 2026-12-02 at 7d128f1 with temporary timers.
/// World ocean-build (17.8 s wall, 32 threads): 37,500 calls, 34.6 thread-s;
/// subject upload 0.56 s, initial segment sort and merge 3.2 s, splitter
/// 17.6 s, graph build and extraction 12.3 s, output cleanup 0.17 s. Repeat
/// refusals of a parent already refused by a sibling are 31% of calls and 43%
/// of uploaded vertices. Denmark with the artifact: about 3,500 calls, 50
/// thread-ms in all. So keeping uploaded segments saves at most the upload
/// share (~0.24 thread-s world); sharing the initial sort is byte-identical
/// (sort keys and merged winding counts do not depend on the clip edges added
/// later) but is worth a vertex-weighted ~1.4 thread-s. Reusing first-pass
/// subject/subject split marks could also be byte-identical, but only if each
/// cut reproduces the combined pair discovery, fragment grid and round flag;
/// its payoff is unmeasured. Noding the subject once and the rect against it
/// changes the engine's segment order and tie rule, an output change that
/// belongs to exact clip state through descent. Reopen only on measured
/// reusable work on a limiting resource: CPU in a saturated phase, or wall on
/// a serial chain. The one serial chain seen (a world low-pass piece of 1.68M
/// vertices cut four times back to back on one worker, ~1.57 s) is a
/// scheduling question - cut the siblings on private scratch in parallel -
/// not a reuse one.
#[hotpath::measure]
pub(crate) fn intersect_rect_into<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    shape: &impl PolygonView<Sp>,
    rect: Rect<Sp>,
    min_area: Area,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    let space = shape.space();
    let mut raw = begin_output(scratch, out);
    if shape.ring_count() == 0 || rect.min_x() >= rect.max_x() || rect.min_y() >= rect.max_y() {
        *out = retag_empty(raw);
        return;
    }

    fill_rect_contour(&mut scratch.rect_contour, rect);
    scratch.overlay.min_output_area = min_area;
    scratch.overlay.clear();
    for (_, ring) in shape.rings() {
        scratch.overlay.add_contour(ring, ShapeType::Subject);
    }
    scratch
        .overlay
        .add_contour(&scratch.rect_contour, ShapeType::Clip);
    scratch
        .overlay
        .overlay_nested(BoolRule::Intersect, &mut raw);
    finish_output(space, scratch, raw, min_area, out);
}

/// Shape-vs-shape Intersect. Production clipping is rect-vs-shape
/// (`intersect_rect_into` and friends); this general form survives only for
/// the coverage arithmetic in the simplifier property tests.
#[cfg(test)]
pub(super) fn intersect_shapes_into<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    subject: &impl PolygonView<Sp>,
    clip: &impl PolygonView<Sp>,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    let mut raw = begin_output(scratch, out);
    if subject.ring_count() == 0 || clip.ring_count() == 0 {
        *out = retag_empty(raw);
        return;
    }
    scratch.overlay.clear();
    scratch.overlay.min_output_area = Area::ZERO;
    for (_, ring) in subject.rings() {
        scratch.overlay.add_contour(ring, ShapeType::Subject);
    }
    for (_, ring) in clip.rings() {
        scratch.overlay.add_contour(ring, ShapeType::Clip);
    }
    scratch
        .overlay
        .overlay_nested(BoolRule::Intersect, &mut raw);
    finish_output(subject.space(), scratch, raw, Area::ZERO, out);
}

fn fill_rect_contour<Sp: SpaceTag>(out: &mut Contour, rect: Rect<Sp>) {
    out.clear();
    out.push(IntPoint::new(rect.min_x(), rect.min_y()));
    out.push(IntPoint::new(rect.max_x(), rect.min_y()));
    out.push(IntPoint::new(rect.max_x(), rect.max_y()));
    out.push(IntPoint::new(rect.min_x(), rect.max_y()));
}

#[hotpath::measure]
pub(crate) fn even_odd_segments_into<Sp: SpaceTag>(
    space: Space<Sp>,
    scratch: &mut IntEmitScratch,
    segments: impl IntoIterator<Item = (IntPoint, IntPoint)>,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    let mut edges: Vec<_> = segments
        .into_iter()
        .filter_map(|(a, b)| (a != b).then_some((a.min(b), a.max(b))))
        .collect();
    edges.sort_unstable();
    let parity_edges = edges
        .chunk_by(|a, b| a == b)
        .filter_map(|copies| (copies.len() % 2 == 1).then_some(copies[0]));
    let mut raw = begin_output(scratch, out);
    scratch.overlay.min_output_area = Area::ZERO;
    scratch.overlay.even_odd_segments(parity_edges, &mut raw);
    finish_output(space, scratch, raw, Area::ZERO, out);
}

#[hotpath::measure]
pub(crate) fn difference_into<'c, Sp: SpaceTag, C: PolygonView<Sp> + 'c>(
    scratch: &mut IntEmitScratch,
    subject: &impl PolygonView<Sp>,
    clips: impl IntoIterator<Item = &'c C>,
    out: &mut Vec<Polygon<Sp, Normalized>>,
) {
    let mut raw = begin_output(scratch, out);
    scratch.overlay.clear();
    scratch.overlay.min_output_area = Area::ZERO;
    for (_, ring) in subject.rings() {
        scratch.overlay.add_contour(ring, ShapeType::Subject);
    }
    for (_, ring) in clips.into_iter().flat_map(PolygonView::rings) {
        scratch.overlay.add_contour(ring, ShapeType::Clip);
    }
    scratch
        .overlay
        .overlay_nested(BoolRule::Difference, &mut raw);
    finish_output(subject.space(), scratch, raw, Area::ZERO, out);
}

/// Difference with certified isolated clips. Each clip has a single
/// contour whose closed region lies in the open fill of the subject, and no
/// two clips touch or nest. The subject may carry holes; a clip touches
/// none of them and encloses none. No boundary can be split or shared, so
/// extraction only reverses the clip contours into holes.
pub(crate) fn difference_disjoint_holes<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    subject: Polygon<Sp, Normalized>,
    clips: Vec<Polygon<Sp, Normalized>>,
) -> Polygon<Sp, Normalized> {
    #[cfg(debug_assertions)]
    let mut expected = {
        let mut expected = Vec::new();
        difference_into(scratch, &subject, &clips, &mut expected);
        expected
    };
    let space = subject.space();
    let mut rings = subject.into_storage();
    for clip in clips {
        let mut shell = clip.into_storage();
        let mut hole = shell.pop().expect("isolated clip has one contour");
        scratch.overlay.contour_pool().recycle(shell);
        hole.reverse();
        let start =
            crate::geometry::rotation::least_rotation_by(hole.len(), |i, j| hole[i].cmp(&hole[j]));
        hole.rotate_left(start);
        rings.push(hole);
    }
    rings[1..].sort_unstable_by_key(|ring| ring[0]);
    let result = Polygon::from_cleaned(space, rings);
    #[cfg(debug_assertions)]
    {
        debug_assert!(expected.len() == 1 && same_contours(&result, &expected[0]));
        scratch.recycle_batch(&mut expected);
    }
    result
}

#[cfg(any(debug_assertions, test))]
pub(crate) fn is_nonzero_fixed_point<Sp: SpaceTag>(
    scratch: &mut IntEmitScratch,
    shape: &Polygon<Sp, Normalized>,
) -> bool {
    let mut normalized = Vec::new();
    let draft = Polygon::copy_from_view(&shape.source_view(), scratch.overlay.contour_pool());
    normalize_into(scratch, draft, Area::ZERO, &mut normalized);
    let same = if let [rebuilt] = normalized.as_slice() {
        same_contours(shape, rebuilt)
    } else {
        false
    };
    scratch.recycle_batch(&mut normalized);
    same
}

#[cfg(any(debug_assertions, test))]
fn same_contours<Sp: SpaceTag>(
    shape: &Polygon<Sp, Normalized>,
    rebuilt: &Polygon<Sp, Normalized>,
) -> bool {
    fn key(ring: &[IntPoint]) -> Vec<IntPoint> {
        let start =
            crate::geometry::rotation::least_rotation_by(ring.len(), |i, j| ring[i].cmp(&ring[j]));
        ring[start..]
            .iter()
            .chain(&ring[..start])
            .copied()
            .collect()
    }

    let holes = |p: &Polygon<Sp, Normalized>| {
        let mut keys: Vec<_> = p.holes().iter().map(|ring| key(ring)).collect();
        keys.sort_unstable();
        keys
    };
    key(shape.outer()) == key(rebuilt.outer()) && holes(shape) == holes(rebuilt)
}

#[cfg(test)]
mod tests {
    use super::super::ring::point_in_contour;
    use super::super::test_support::{assert_winding, p, square_shape};
    use super::super::{frame::grid::Grid, test_support::fixture};
    use super::*;
    const GRID: Grid<0> = Grid::new();

    #[test]
    fn normalize_figure_8_input_to_two_simple_polygons() {
        let shape = vec![vec![p(0, 0), p(20, 20), p(0, 20), p(20, 0)]];
        let shapes = normalize(shape, Area::ZERO);
        assert_eq!(shapes.len(), 2);
        for shape in &shapes {
            assert_winding(&fixture(GRID.space(), shape.clone()).expect("normalized polygon"));
        }
    }

    /// The normal-form certificate promises that normalizing the shape again
    /// returns the same ring from the same start. Check that on seeded
    /// single contours, and that only the perfect, correctly wound route
    /// mints it: reversed and rebuilt outputs stay uncertified.
    #[test]
    fn normal_form_certificate_is_an_exact_fixed_point() {
        use super::super::polygon::into_fragments;
        fn certified(out: Vec<Polygon<Base, Normalized>>) -> Vec<(bool, Vec<Contour>)> {
            into_fragments(out)
                .into_iter()
                .map(|p| (p.is_normal_form(), p.into_storage()))
                .collect()
        }
        type Base = super::super::frame::Base<0>;
        let mut scratch = IntEmitScratch::new();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |upper: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            i32::try_from((state >> 33) % upper).expect("small")
        };
        let mut minted = 0;
        for _ in 0..4_000 {
            let n = 3 + usize::try_from(next(10)).expect("small");
            let ring: Vec<IntPoint> = (0..n).map(|_| p(next(48), next(48))).collect();
            let mut out = Vec::new();
            let draft = fixture(GRID.space(), vec![ring]).expect("ring");
            normalize_into(&mut scratch, draft, Area::ZERO, &mut out);
            for (normal_form, rings) in certified(out) {
                if !normal_form {
                    continue;
                }
                minted += 1;
                let mut again = Vec::new();
                let draft = fixture(GRID.space(), rings.clone()).expect("ring");
                normalize_into(&mut scratch, draft, Area::ZERO, &mut again);
                assert_eq!(certified(again), vec![(true, rings)]);
            }
        }
        assert!(minted > 100, "seeded rings exercise the certificate");

        let mut out = Vec::new();
        let ccw = fixture(GRID.space(), square_shape(0, 10)).expect("square");
        normalize_into(&mut scratch, ccw, Area::ZERO, &mut out);
        assert!(matches!(certified(out).as_slice(), [(true, _)]));
        let mut out = Vec::new();
        let mut cw = square_shape(0, 10);
        cw[0].reverse();
        let cw = fixture(GRID.space(), cw).expect("square");
        normalize_into(&mut scratch, cw, Area::ZERO, &mut out);
        assert!(matches!(certified(out).as_slice(), [(false, _)]));
        let mut out = Vec::new();
        let bowtie = vec![vec![p(0, 0), p(20, 20), p(0, 20), p(20, 0)]];
        let bowtie = fixture(GRID.space(), bowtie).expect("bowtie");
        normalize_into(&mut scratch, bowtie, Area::ZERO, &mut out);
        let out = certified(out);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|(normal_form, _)| !normal_form));
    }

    #[test]
    fn normalize_sub_min_area_contour_dropped() {
        let shapes = normalize(square_shape(0, 10), Area::from_u64(256));
        assert!(shapes.is_empty());
    }

    #[test]
    fn intersect_rect_concave_polygon_crossing_rect_edge_twice_splits() {
        let shape = vec![vec![
            p(0, 0),
            p(10, 0),
            p(10, 2),
            p(2, 2),
            p(2, 8),
            p(10, 8),
            p(10, 10),
            p(0, 10),
        ]];
        let out = intersect_rect(&shape, Rect::new(GRID.space(), 5, 0, 12, 10), Area::ZERO);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn intersect_rect_hole_entirely_inside_rect_outputs_rect_outer_and_hole() {
        let shape = vec![
            vec![p(0, 0), p(10, 0), p(10, 10), p(0, 10)],
            vec![p(3, 3), p(3, 7), p(7, 7), p(7, 3)],
        ];
        let out = intersect_rect(&shape, Rect::new(GRID.space(), 0, 0, 10, 10), Area::ZERO);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].len(), 2);
        assert_winding(&fixture(GRID.space(), out[0].clone()).expect("normalized polygon"));
    }

    #[test]
    fn intersect_rect_hole_partially_crossing_rect() {
        let shape = vec![
            vec![p(0, 0), p(10, 0), p(10, 10), p(0, 10)],
            vec![p(4, -2), p(4, 5), p(6, 5), p(6, -2)],
        ];
        let out = intersect_rect(&shape, Rect::new(GRID.space(), 0, 0, 10, 10), Area::ZERO);
        assert!(!out.is_empty());
        assert!(out.iter().all(|shape| {
            !point_in_contour(5, 2, &shape[0])
                || shape[1..].iter().any(|hole| point_in_contour(5, 2, hole))
        }));
    }

    #[test]
    fn intersect_rect_output_winding_satisfies_invariant() {
        let shape = square_shape(0, 10);
        let out = intersect_rect(&shape, Rect::new(GRID.space(), 2, 2, 8, 8), Area::ZERO);
        assert_eq!(out.len(), 1);
        assert_winding(&fixture(GRID.space(), out[0].clone()).expect("normalized polygon"));
    }

    #[test]
    fn bounds_boolean_skipped_when_bbox_contained() {
        // A shape whose ring rotation i_overlay would canonicalize: if the
        // containment fast path is taken, the ring comes back VERBATIM.
        let ring: Contour = vec![p(500, 500), p(900, 500), p(900, 900), p(500, 900)];
        let shape = fixture(GRID.space(), vec![ring.clone()]).expect("fixture outer");
        let bb = shape.bbox();
        let data = Rect::new(GRID.space(), 0, 0, 4096, 4096);
        assert!(bb.min_x() >= data.min_x() && bb.max_x() <= data.max_x());
        // The skip is in ocean/emit.rs push_quantized_pieces; its observable
        // contract is verbatim passthrough - assert the geometric identity
        // the skip relies on: intersect of a contained shape equals itself
        // up to ring rotation, so passthrough is legal.
        let mut out = Vec::new();
        intersect_rect_into(
            &mut IntEmitScratch::new(),
            &shape,
            data,
            Area::ZERO,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        let mut got: Vec<(i32, i32)> = out[0].outer().iter().map(|q| (q.x, q.y)).collect();
        let want: Vec<(i32, i32)> = ring.iter().map(|q| (q.x, q.y)).collect();
        // rotation-normalize both
        fn rot_min(v: &[(i32, i32)]) -> Vec<(i32, i32)> {
            let n = v.len();
            let m = (0..n).min_by_key(|&i| v[i]).unwrap_or(0);
            (0..n).map(|i| v[(m + i) % n]).collect()
        }
        got = rot_min(&got);
        assert_eq!(got, rot_min(&want));
    }
}
