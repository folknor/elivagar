use super::tile::{line_is_subpixel, localize_piece, localize_point};
use super::{BaseLine, BaseRect, IntPoint, LineScratch, OSM_GRID};
use super::{clip::for_each_piece, cover::line_cover, quantize::quantize_line, simplify::simplify};
use crate::geometry::poly::frame::grid::Grid;
use crate::geometry::poly::polygon::ContourPool;
use crate::geometry::projection::Point;
use crate::tiling::MAX_ZOOM;

fn merc(x: f64, y: f64) -> Point {
    let scale = f64::from(i32::try_from(Grid::<MAX_ZOOM>::SCALE).expect("base scale"));
    Point::new(x / scale, y / scale)
}

fn quantized(coords: &[(f64, f64)], pins: &[bool], closed: bool) -> BaseLine {
    let src: Vec<_> = coords.iter().map(|&(x, y)| merc(x, y)).collect();
    let mut line = BaseLine::default();
    quantize_line(&src, pins, closed, false, &mut line).expect("representable test line");
    line
}

fn p(x: i32, y: i32) -> IntPoint {
    IntPoint::new(x, y)
}

fn rect(x0: i32, y0: i32, x1: i32, y1: i32) -> BaseRect {
    BaseRect::new(OSM_GRID.space(), x0, y0, x1, y1)
}

/// Every cell's pieces from the routed walk equal the whole-line walk's, and
/// cells the router omits have none. Vertices sit on and beside buffer edges,
/// corners and the world edge, where the closed-bound rules bite.
#[test]
fn routed_clip_matches_the_whole_line_walk() {
    use super::clip::for_each_piece_of;
    use super::route::route;
    let z = 10;
    let size = i32::try_from(OSM_GRID.tile_size(z)).expect("tile size");
    let buffer = crate::geometry::poly::space::TILE_BUFFER_I32 << OSM_GRID.shift(z);
    let offsets = [0, 1, -1, buffer, buffer + 1, -buffer, -buffer - 1, size / 3];
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).expect("31 bits") % n
    };
    let mut scratch = LineScratch::default();
    for _ in 0..400 {
        let len = 2 + next(12);
        let mut line: Vec<IntPoint> = Vec::new();
        for _ in 0..len {
            let coord = |t: usize, o: usize| i32::try_from(t).expect("small") * size + offsets[o];
            let q = p(
                coord(next(5), next(offsets.len())),
                coord(next(5), next(offsets.len())),
            );
            if line.last() != Some(&q) {
                line.push(q);
            }
        }
        if line.len() < 2 {
            continue;
        }
        let bbox = crate::geometry::poly::space::point_bbox(OSM_GRID.space(), line.iter())
            .expect("points");
        let Some(cover) = line_cover(bbox, z) else {
            continue;
        };
        assert!(route(&line, cover, z, &mut scratch.pairs));
        let ((tx0, tx1), (ty0, _)) = cover.bounds();
        let width = u64::from(tx1 - tx0 + 1);
        for (index, cell) in cover.cells().enumerate() {
            let rect = OSM_GRID.buffered_rect(cell);
            let mut whole = Vec::new();
            for_each_piece(&line, rect, &mut scratch.piece, |q| whole.push(q.to_vec()));
            let index = u64::try_from(index).expect("index");
            let segments: Vec<usize> = scratch
                .pairs
                .iter()
                .filter(|&&k| k >> 32 == index)
                .map(|&k| usize::try_from(k & 0xffff_ffff).expect("segment"))
                .collect();
            assert_eq!(
                (u64::from(cell.tx() - tx0), u64::from(cell.ty() - ty0)),
                (index % width, index / width)
            );
            let mut routed = Vec::new();
            for_each_piece_of(&line, segments, rect, &mut scratch.piece, |q| {
                routed.push(q.to_vec());
            });
            assert_eq!(routed, whole, "line {line:?} cell {cell:?}");
        }
    }
}

fn pieces(line: &[IntPoint]) -> Vec<Vec<IntPoint>> {
    let mut result = Vec::new();
    let mut scratch = LineScratch::default();
    for_each_piece(line, rect(0, 0, 100, 100), &mut scratch.piece, |piece| {
        result.push(piece.to_vec());
    });
    result
}

#[test]
fn quantize_carries_closure_from_the_source() {
    let open = quantized(&[(0., 0.), (3., 1.), (1., 0.)], &[], false);
    assert!(!open.closed);
    assert_eq!(open.bbox(), rect(0, 0, 3, 1));
    let nearly_closed = quantized(&[(0., 0.), (3., 1.), (0.1, 0.)], &[], false);
    assert!(!nearly_closed.closed);
    assert_eq!(nearly_closed.points.first(), nearly_closed.points.last());
    let closed = quantized(&[(0., 0.), (3., 1.), (3.1, 1.), (0., 0.)], &[], true);
    assert!(closed.closed);
    assert_eq!(closed.points, [p(0, 0), p(3, 1), p(0, 0)]);
}

#[test]
fn quantize_ors_pins_across_collapsed_runs_and_the_storage_boundary() {
    let line = quantized(
        &[(0., 0.), (0.1, 0.), (3., 0.), (3., 0.1), (0., 0.)],
        &[false, false, false, true, true],
        true,
    );
    assert_eq!(line.pins, [true, true, true]);
}

#[test]
fn quantize_refuses_a_copy_outside_i32() {
    // The bound is the overlay interval, not the full i32 range.
    let unit = 1.0 / f64::from(1 << 26);
    for x in [-16.0, 16.0 - unit] {
        let mut line = BaseLine::default();
        quantize_line(&[Point::new(x, 0.)], &[], false, false, &mut line)
            .expect("inside the overlay interval");
    }
    for x in [16.0, -16.0 - unit, 32.0, f64::INFINITY, f64::NAN] {
        assert!(
            quantize_line(
                &[Point::new(x, 0.)],
                &[],
                false,
                false,
                &mut BaseLine::default()
            )
            .is_err()
        );
    }
}

#[test]
fn cover_includes_the_low_side_tile_on_an_exact_buffer_edge() {
    let cover = line_cover(rect(4224, 512, 4224, 513), 14).expect("covered");
    assert_eq!(
        cover
            .cells()
            .map(crate::geometry::poly::frame::grid::Cell::tx)
            .collect::<Vec<_>>(),
        [0, 1]
    );
}

#[test]
fn cover_beyond_the_world_is_empty() {
    assert!(line_cover(rect(-4096, 0, -129, 100), 14).is_none());
}

#[test]
fn cover_polar_row_lands_in_last_row() {
    let y = i32::try_from(Grid::<MAX_ZOOM>::SCALE).expect("world fits");
    let cover = line_cover(rect(20, y, 21, y), 14).expect("covered");
    assert!(cover.cells().all(|c| c.ty() == 16383));
}

#[test]
fn clip_reversed_segment_gives_identical_crossings() {
    let [a, b] = [p(-3, 1), p(103, 74)];
    let mut forward = pieces(&[a, b]);
    forward[0].reverse();
    assert_eq!(pieces(&[b, a]), forward);
}

#[test]
fn clip_outside_excursion_whose_crossings_snap_together_still_splits() {
    assert_eq!(
        pieces(&[p(20, 1), p(-1, 0), p(20, 0)]),
        [vec![p(20, 1), p(0, 0)], vec![p(0, 0), p(20, 0)]]
    );
}

#[test]
fn clip_zero_length_interior_edge_keeps_one_run() {
    let [a, mid, b] = [p(10, 20), p(15, 20), p(20, 20)];
    assert_eq!(pieces(&[a, mid, mid, b]), [vec![a, mid, b]]);
}

#[test]
fn clip_segment_collinear_with_the_bound_emits_on_it() {
    assert_eq!(pieces(&[p(0, -1), p(0, 12)]), [vec![p(0, 0), p(0, 12)]]);
}

#[test]
fn clip_vertex_touching_the_bound_from_outside_emits_nothing() {
    assert!(pieces(&[p(-1, 3), p(0, 4), p(-1, 5)]).is_empty());
}

#[test]
fn clip_quantization_moves_the_entry_near_an_endpoint() {
    let line = quantized(&[(-0.49, 0.), (0.51, 100.)], &[], false);
    assert_eq!(pieces(&line.points), [vec![p(0, 0), p(1, 100)]]);
}

#[test]
fn clip_parallel_segment_a_quarter_unit_outside_becomes_a_boundary_piece() {
    let line = quantized(&[(-0.25, 5.), (-0.25, 10.)], &[], false);
    assert_eq!(pieces(&line.points), [vec![p(0, 5), p(0, 10)]]);
}

#[test]
fn clip_cut_endpoints_rescale_onto_the_buffer_bound() {
    for z in 0..=MAX_ZOOM {
        let cell = OSM_GRID.cell(z, 0, 0).expect("first tile");
        let bounds = OSM_GRID.buffered_rect(cell);
        let mut piece = Vec::new();
        let mut tile = Vec::new();
        for_each_piece(
            &[p(bounds.min_x() - 1, 0), p(bounds.max_x() + 1, 1)],
            bounds,
            &mut piece,
            |run| {
                localize_piece(run, cell, &mut tile);
                assert_eq!([tile[0].0, tile[1].0], [-128, 4224]);
                assert!(!line_is_subpixel(&tile));
            },
        );
        assert_eq!(tile.len(), 2);
    }
}

#[test]
fn localize_matches_polygon_localize_for_a_shared_vertex() {
    let shared = merc(123_456.6, 234_567.4);
    let mut scratch = LineScratch::default();
    quantize_line(&[shared], &[], false, false, &mut scratch.base).expect("representable");
    let shape = OSM_GRID
        .quantize_into(
            &[
                shared,
                merc(4_000_000., 234_567.),
                merc(123_457., 4_000_000.),
            ],
            &[],
            &mut ContourPool::default(),
        )
        .expect("representable")
        .expect("triangle");
    let polygon_point = shape
        .outer()
        .iter()
        .copied()
        .find(|p| p.x == 123_457 && p.y == 234_567)
        .expect("surviving polygon vertex");
    for z in 0..=MAX_ZOOM {
        let size = OSM_GRID.tile_size(z);
        let tile_index = |axis| u32::try_from(i64::from(axis) / size).expect("world tile");
        let tx = tile_index(polygon_point.x);
        let ty = tile_index(polygon_point.y);
        let cell = OSM_GRID.cell(z, tx, ty).expect("owning tile");
        localize_piece(&scratch.base.points, cell, &mut scratch.tile);
        let shift = OSM_GRID.shift(z);
        let rescale = |axis| {
            if shift == 0 {
                axis
            } else {
                crate::geometry::poly::space::shift_round(axis, shift)
            }
        };
        let origin = |tile| i32::try_from(tile).expect("tile fits") * 4096;
        let coords = (
            rescale(polygon_point.x) - origin(tx),
            rescale(polygon_point.y) - origin(ty),
        );
        assert_eq!(scratch.tile, [coords]);
        assert_eq!(localize_point(polygon_point, z, tx, ty), coords);
        let direct = |v: f64, tile| ((v * f64::from(1 << z) - f64::from(tile)) * 4096.).round();
        assert!((f64::from(coords.0) - direct(shared.x, tx)).abs() <= 1.0);
        assert!((f64::from(coords.1) - direct(shared.y, ty)).abs() <= 1.0);
    }
}

#[test]
fn localize_at_z14_takes_the_identity_path() {
    assert_eq!(localize_point(p(4095, 8193), 14, 1, 2), (-1, 1));
}

#[test]
fn localize_point_at_z14_matches_the_float_formula() {
    for x in [0., 1.4, 4095.49, 4095.75, 4096., 8191.5] {
        let point = merc(x, 1234.5);
        let tx = u32::from(x >= 4096.);
        let (px, py) = localize_point(OSM_GRID.quantize_point(point).expect("in world"), 14, tx, 0);
        assert_eq!(
            f64::from(px).to_bits(),
            ((point.x * 16384. - f64::from(tx)) * 4096.)
                .round()
                .to_bits()
        );
        assert_eq!(
            f64::from(py).to_bits(),
            (point.y * 16384. * 4096.).round().to_bits()
        );
    }
    assert_eq!(
        localize_point(
            OSM_GRID.quantize_point(merc(4096., 0.)).expect("edge"),
            14,
            0,
            0
        )
        .0,
        4096
    );
}

fn simplified(line: &BaseLine, tol: i64) -> BaseLine {
    let mut scratch = LineScratch::default();
    simplify(line, tol, &mut scratch.simplified, &mut scratch.dp);
    scratch.simplified
}

#[test]
fn dp_keeps_strictly_over_tolerance() {
    let line = quantized(&[(0., 0.), (10., 3.), (20., 0.)], &[], false);
    assert_eq!(simplified(&line, 3).points, [p(0, 0), p(20, 0)]);
    assert_eq!(simplified(&line, 2).points, line.points);
}

#[test]
fn collapsed_closed_line_keeps_its_two_sweep_chord() {
    let line = quantized(&[(0., 0.), (1., 1.), (20., 0.), (0., 0.)], &[], true);
    assert_eq!(simplified(&line, 10).points, [p(0, 0), p(20, 0), p(0, 0)]);
}

#[test]
fn closed_dp_independent_of_rotation_for_a_fixed_base_cycle() {
    let mut coords = [(0., 0.), (10., 3.), (20., 0.), (10., -7.), (2., -2.)];
    let mut pins = [false, true, false, false, false];
    let mut expected = None;
    for _ in 0..coords.len() {
        let mut ring = coords.to_vec();
        ring.push(coords[0]);
        let mut line = simplified(&quantized(&ring, &pins, true), 4);
        line.canonicalize_cycle();
        assert_eq!(
            *expected.get_or_insert_with(|| line.points.clone()),
            line.points
        );
        coords.rotate_left(1);
        pins.rotate_left(1);
    }
}

#[test]
fn dp_output_within_tolerance_of_the_quantized_source() {
    let mut state = 123_u32;
    for tol in [1, 4, 16, 40] {
        for _ in 0..40 {
            let coords: Vec<_> = (0..50)
                .map(|x| {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    (f64::from(x * 3), f64::from(state >> 26))
                })
                .collect();
            let line = quantized(&coords, &[], false);
            let output = simplified(&line, tol);
            for &p in &line.points {
                assert!(output.points.windows(2).any(|edge| {
                    let (num, den) =
                        super::simplify::tests::reference_distance(p, edge[0], edge[1]);
                    num <= u128::try_from(tol * tol).expect("positive tolerance") * den
                }));
            }
        }
    }
}

#[test]
fn one_level_build_matches_a_run_per_tolerance() {
    use super::simplify::{build_levels, extract};
    let tols = [64, 32, 32, 16, 8, 4, 2, 1];
    let mut state = 7_u32;
    let mut next = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state >> 16
    };
    for case in 0..400 {
        let len = 3 + next() as usize % 40;
        // A coarse grid makes coincident vertices and distance ties common.
        let mut coords: Vec<_> = (0..len)
            .map(|_| (f64::from(next() % 24), f64::from(next() % 24)))
            .collect();
        let closed = case % 3 == 0;
        if closed {
            coords.push(coords[0]);
        }
        let pins: Vec<_> = (0..coords.len()).map(|_| next() % 7 == 0).collect();
        let line = quantized(&coords, if case % 2 == 0 { &pins } else { &[] }, closed);
        if line.points.len() < 2 || (closed && line.points.iter().all(|&q| q == line.points[0])) {
            continue;
        }
        let mut scratch = LineScratch::default();
        for skip in 0..tols.len() {
            build_levels(&line, &tols[skip..], &mut scratch.dp);
            for (k, &tol) in tols[skip..].iter().enumerate() {
                extract(
                    &line,
                    u8::try_from(k).expect("few levels"),
                    &mut scratch.simplified,
                    &scratch.dp,
                );
                let single = simplified(&line, tol);
                assert_eq!(
                    scratch.simplified.points, single.points,
                    "case {case} tol {tol}"
                );
                assert_eq!(
                    scratch.simplified.pins, single.pins,
                    "case {case} tol {tol}"
                );
            }
        }
    }
}

#[test]
fn shared_edge_pinning_preserves_endpoints() {
    let coords = [(0., 1.), (10., 0.), (20., 1.), (30., 0.), (40., 1.)];
    let mut reversed = coords;
    reversed.reverse();
    let pins = [false, true, false, true, false];
    for points in [coords, reversed] {
        let output = simplified(&quantized(&points, &pins, false), 16);
        assert!(output.points.contains(&p(10, 0)));
        assert!(output.points.contains(&p(30, 0)));
    }
}

#[test]
fn isolated_shared_segment_simplification_is_identical() {
    let mut coords = [(0., 0.), (10., 1.), (20., -2.), (30., 0.)];
    let forward = simplified(&quantized(&coords, &[], false), 3);
    coords.reverse();
    let mut reverse = simplified(&quantized(&coords, &[], false), 3);
    reverse.points.reverse();
    assert_eq!(forward.points, [p(0, 0), p(30, 0)]);
    assert_eq!(forward.points, reverse.points);
}
