use super::graph::select;
use super::lift::{Lifted, Position, lift_way};
use super::*;
use crate::geometry::poly::{IntPoint, boolean, ring::point_in_contour};
use crate::geometry::projection::{Point, project_e7};

use MemberRole::{Blank, Inner, Outer};

type Xy = (i32, i32);

fn member(role: MemberRole, first_ref: i64, last_ref: i64, points: &[Xy]) -> MemberWay {
    MemberWay {
        role,
        first_ref,
        last_ref,
        coords: points.iter().map(|&(x, y)| LatLonE7::new(-y, x)).collect(),
    }
}

fn ring(role: MemberRole, id: i64, points: &[Xy]) -> MemberWay {
    let mut way = member(role, id, id, points);
    way.coords.push(way.coords[0]);
    way
}

fn rect(role: MemberRole, id: i64, x0: i32, y0: i32, x1: i32, y1: i32) -> MemberWay {
    ring(role, id, &[(x0, y0), (x1, y0), (x1, y1), (x0, y1)])
}

fn p((x, y): Xy) -> IntPoint {
    GRID.quantize_point(project_e7(-y, x))
        .expect("fixture is in the world")
}

fn fill(components: &[Component], point: Xy) -> bool {
    let IntPoint { x, y } = p(point);
    components.iter().any(|c| {
        point_in_contour(x, y, c.polygon.outer())
            && !c
                .polygon
                .holes()
                .iter()
                .any(|hole| point_in_contour(x, y, hole))
    })
}

fn assembled(members: &[MemberWay]) -> (Vec<Component>, AssemblyStats) {
    let mut scratch = IntEmitScratch::new();
    let (components, stats) = assemble_with_stats(members, &mut scratch);
    for component in &components {
        assert!(boolean::is_nonzero_fixed_point(
            &mut scratch,
            &component.polygon
        ));
    }
    (components, stats)
}

fn storage(components: &[Component]) -> Vec<Vec<Vec<IntPoint>>> {
    components
        .iter()
        .map(|c| c.polygon.rings().map(|(_, r)| r.clone()).collect())
        .collect()
}

fn permutations(ways: &mut [MemberWay], index: usize, f: &mut impl FnMut(&[MemberWay])) {
    if index == ways.len() {
        f(ways);
        return;
    }
    for other in index..ways.len() {
        ways.swap(index, other);
        permutations(ways, index + 1, f);
        ways.swap(index, other);
    }
}

fn triangles() -> Vec<MemberWay> {
    let points = [
        (3000, 3000),
        (1000, 1000),
        (1000, 5000),
        (5000, 1000),
        (5000, 5000),
    ];
    [(0, 1), (1, 2), (2, 0), (0, 3), (3, 4), (4, 0)]
        .into_iter()
        .map(|(a, b)| {
            member(
                Outer,
                i64::try_from(a).expect("fixture id"),
                i64::try_from(b).expect("fixture id"),
                &[points[a], points[b]],
            )
        })
        .collect()
}

#[test]
fn articulation_triangles_independent_of_member_order() {
    let mut ways = triangles();
    let (components, _) = assembled(&ways);
    assert_eq!(components.len(), 2);
    assert!(!fill(&components, (3000, 2000)));
    let expected = storage(&components);
    permutations(&mut ways, 0, &mut |ordered| {
        assert_eq!(storage(&assembled(ordered).0), expected);
    });
}

fn paths(ys: &[i32]) -> Vec<MemberWay> {
    ys.iter()
        .map(|&y| member(Outer, 1, 2, &[(1000, 3000), (3000, y), (5000, 3000)]))
        .collect()
}

#[test]
fn four_path_lenses_fill_by_parity() {
    let (components, _) = assembled(&paths(&[1000, 2000, 4000, 5000]));
    assert_eq!(components.len(), 2);
    for inside in [(3000, 1500), (3000, 4500)] {
        assert!(fill(&components, inside));
    }
    assert!(!fill(&components, (3000, 3000)));
}

#[test]
fn bridge_between_triangles_keeps_both() {
    let mut ways = triangles();
    for way in &mut ways[3..] {
        way.first_ref += 10;
        way.last_ref += 10;
        for point in &mut way.coords {
            point.lon += 2000;
        }
    }
    ways.push(member(Outer, 0, 10, &[(3000, 3000), (5000, 3000)]));
    let (components, stats) = assembled(&ways);
    assert_eq!(components.len(), 2);
    assert_eq!(stats.unclosed_chains, 1);
}

#[test]
fn theta_keeps_two_smallest_chains_whatever_the_segmentation() {
    let mut ways = paths(&[1000, 2000, 4000]);
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.unclosed_chains, 1);
    assert!(fill(&components, (3000, 3000)));
    assert!(!fill(&components, (3000, 1500)));
    ways.remove(0);
    ways.push(member(Outer, 9, 2, &[(3000, 1000), (5000, 3000)]));
    ways.push(member(Outer, 1, 9, &[(1000, 3000), (3000, 1000)]));
    assert_eq!(storage(&assembled(&ways).0), storage(&components));
}

#[test]
fn theta_with_pendant_tail_reaches_even_fixed_point() {
    let mut ways = paths(&[1000, 2000, 4000]);
    ways.push(member(Outer, 2, 10, &[(5000, 3000), (6000, 3000)]));
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.unclosed_chains, 2);
    assert_eq!(components.len(), 1);
}

#[test]
fn duplicate_endpoint_ids_with_different_e7_fall_to_salvage() {
    let ways = [
        member(Outer, 1, 2, &[(1000, 1000), (6000, 1000)]),
        member(Outer, 2, 3, &[(6000, 1001), (3000, 6000)]),
        member(Outer, 3, 4, &[(3000, 6000), (1000, 1000)]),
        member(Outer, 5, 6, &[(6000, 1000), (6000, 1001)]),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.unclosed_chains, 0);
    assert!(fill(&components, (3000, 2500)));
}

#[test]
fn duplicate_node_closure_closes_by_e7_salvage() {
    let closed = [(1000, 1000), (5000, 1000), (1000, 5000), (1000, 1000)];
    let (components, stats) = assembled(&[member(Outer, 1, 2, &closed)]);
    assert_eq!(stats.unclosed_chains, 0);
    assert!(fill(&components, (1500, 1500)));
}

#[test]
fn explicit_outer_with_blank_closing_member_survives() {
    let ways = [
        member(Outer, 1, 2, &[(1000, 1000), (5000, 1000), (1000, 5000)]),
        member(Blank, 2, 1, &[(1000, 5000), (1000, 1000)]),
    ];
    assert!(fill(&assembled(&ways).0, (1500, 1500)));
}

#[test]
fn blank_roles_alternate_by_depth_independent_of_member_order() {
    // Strictly nested rectangles keep every cycle disjoint from the others.
    let probes = [
        ((1500, 5000), true),
        ((2500, 5000), false),
        ((3500, 5000), true),
        ((5000, 5000), false),
    ];
    for blank_mask in 0..(1 << probes.len()) {
        let mut ways = [1000, 2000, 3000, 4000].map(|inset| {
            let depth = inset / 1000 - 1;
            let role = if blank_mask & (1 << depth) != 0 {
                Blank
            } else if depth % 2 == 0 {
                Outer
            } else {
                Inner
            };
            let far = 10_000 - inset;
            rect(role, i64::from(depth + 1), inset, inset, far, far)
        });
        permutations(&mut ways, 0, &mut |ordered| {
            let (components, _) = assembled(ordered);
            for (depth, &(probe, expected)) in probes.iter().enumerate() {
                assert_eq!(
                    fill(&components, probe),
                    expected,
                    "depth {depth}, blank mask {blank_mask:04b}, member order {:?}",
                    ordered.iter().map(|way| way.first_ref).collect::<Vec<_>>()
                );
            }
        });
    }
}

#[test]
fn touching_hole_survives_ring_rotation_and_reversal() {
    let mut inner = [(1000, 3000), (2600, 2100), (3300, 3000), (2600, 3900)];
    for _ in 0..2 {
        inner.reverse();
        for _ in 0..inner.len() {
            inner.rotate_left(1);
            let ways = [
                rect(Outer, 1, 1000, 1000, 5000, 5000),
                ring(Blank, 2, &inner),
            ];
            let (components, stats) = assembled(&ways);
            assert_eq!(stats.orphan_inners, 0);
            assert!(!fill(&components, (2000, 3000)));
            assert!(fill(&components, (3500, 3500)));
        }
    }
}

#[test]
fn hole_with_all_vertices_on_shell_uses_edge_interiors() {
    let ways = [
        rect(Outer, 1, 1000, 1000, 5000, 5000),
        ring(
            Blank,
            2,
            &[(1000, 3000), (3000, 1000), (5000, 3000), (3000, 5000)],
        ),
    ];
    let (components, _) = assembled(&ways);
    assert_eq!(components.len(), 4);
    assert!(!fill(&components, (3000, 3000)));
}

#[test]
fn collapsed_annulus_cancels_both_directions_of_nesting() {
    for (outer, inner) in [(Outer, Blank), (Blank, Inner)] {
        let ways = [
            rect(outer, 1, 998, 998, 5000, 5000),
            rect(inner, 2, 999, 999, 4999, 4999),
        ];
        assert!(assembled(&ways).0.is_empty());
    }
}

#[test]
fn inner_annulus_island_covered_by_second_inner_stays_empty() {
    let ways = [
        rect(Outer, 1, 500, 500, 7500, 7500),
        ring(
            Inner,
            2,
            &[(1000, 1000), (6500, 1000), (6500, 6500), (1000, 6500)],
        ),
        ring(
            Inner,
            3,
            &[(1000, 1000), (5000, 2000), (5000, 5000), (2000, 5000)],
        ),
        rect(Inner, 4, 900, 900, 5500, 5500),
    ];
    let (components, _) = assembled(&ways);
    assert!(!fill(&components, (3500, 3500)));
    assert!(fill(&components, (7000, 7000)));
}

#[test]
fn network_with_two_holes_assigns_each_to_its_host() {
    let ways = [
        rect(Outer, 1, 1000, 1000, 3500, 3500),
        rect(Outer, 2, 3500, 3500, 6000, 6000),
        ring(Inner, 3, &[(3500, 3500), (1500, 3300), (3300, 1500)]),
        ring(Inner, 4, &[(3500, 3500), (5500, 3700), (3700, 5500)]),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert_eq!(components.len(), 2);
    assert!(!fill(&components, (2800, 2800)));
    assert!(!fill(&components, (4200, 4200)));
    assert!(fill(&components, (1500, 1500)));
    assert!(fill(&components, (5500, 5500)));
}

#[test]
fn articulation_island_and_blank_hole_get_their_roles() {
    let mut ways = triangles();
    ways.push(rect(Blank, 20, 1200, 2550, 1550, 2950));
    ways.push(rect(Outer, 21, 1280, 2650, 1460, 2850));
    let (components, _) = assembled(&ways);
    assert!(!fill(&components, (1230, 2600)));
    assert!(fill(&components, (1350, 2750)));
}

#[test]
fn pass3_prefers_role_continuity_at_junctions() {
    let a = (1000, 3000);
    let b = (6000, 3000);
    let mut ways = [
        member(Outer, 1, 2, &[a, (3000, 5500), b]),
        member(Inner, 1, 2, &[a, (3000, 4500), b]),
        member(Blank, 1, 3, &[a, (3000, 2000)]),
        member(Outer, 3, 2, &[(3000, 2000), b]),
        member(Inner, 1, 4, &[a, (3000, 3500)]),
        member(Blank, 4, 2, &[(3000, 3500), b]),
    ];
    permutations(&mut ways, 0, &mut |members| {
        let cycles = select(members, &mut AssemblyStats::default());
        assert_eq!(cycles.len(), 2);
        for (role, y1, y2) in [(Outer, 5500, 2000), (Inner, 4500, 3500)] {
            let cycle = cycles
                .iter()
                .find(|c| c.role == role)
                .expect("role-continuous cycle");
            assert!(cycle.points.contains(&(3000, -y1)));
            assert!(cycle.points.contains(&(3000, -y2)));
        }
        let (components, _) = assembled(members);
        assert!(fill(&components, (3000, 5000)));
        assert!(!fill(&components, (3000, 4000)));
    });
}

#[test]
fn parallel_chains_with_equal_e7_order_by_id() {
    let a = (1000, 3000);
    let b = (5000, 3000);
    let m = (3000, 2000);
    let ways = [
        member(Outer, 1, 3, &[a, m]),
        member(Outer, 3, 2, &[m, b]),
        member(Outer, 1, 4, &[a, m]),
        member(Outer, 4, 2, &[m, b]),
        member(Outer, 1, 2, &[a, (3000, 4000), b]),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.unclosed_chains, 2);
    assert!(fill(&components, (3000, 3000)));
}

#[test]
fn duplicate_member_with_conflicting_roles_is_order_independent() {
    let mut ways = [
        rect(Outer, 1, 1000, 1000, 5000, 5000),
        rect(Outer, 2, 2000, 2000, 4000, 4000),
        rect(Inner, 2, 2000, 2000, 4000, 4000),
    ];
    permutations(&mut ways, 0, &mut |members| {
        let (components, stats) = assembled(members);
        assert_eq!(stats.duplicate_members, 1);
        assert!(!fill(&components, (3000, 3000)));
    });
}

#[test]
fn seam_hole_disjoint_from_shell_stays_a_hole() {
    for role in [Blank, Inner] {
        let ways = [
            ring(
                Outer,
                1,
                &[
                    (1_799_994_000, 1000),
                    (-1_799_994_000, 1000),
                    (-1_799_994_000, 5000),
                    (1_799_994_000, 5000),
                ],
            ),
            rect(role, 2, 1_799_995_000, 2000, 1_799_999_000, 4000),
        ];
        let (components, stats) = assembled(&ways);
        assert_eq!(stats.orphan_inners, 0);
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].polygon.holes().len(), 1);
    }
}

#[test]
fn inner_straddling_two_outer_regions_stays_a_hole() {
    let ways = [
        rect(Outer, 1, 1000, 1000, 3500, 5000),
        rect(Outer, 2, 3500, 1000, 6000, 5000),
        rect(Inner, 3, 2500, 2000, 4500, 4000),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert!(!fill(&components, (3000, 3000)));
    assert!(!fill(&components, (4000, 3000)));
    assert!(fill(&components, (5500, 3000)));
}

#[test]
fn hole_reaching_past_its_shell_by_a_sliver_stays_a_hole() {
    // The hole shares no node with the shell and its west vertices sit a
    // couple of base cells outside the shell's west edge, which is all a
    // vertex mapped onto that edge needs once both are quantized.
    let ways = [
        rect(Outer, 1, 1000, 1000, 9000, 9000),
        ring(
            Inner,
            2,
            &[(900, 3000), (4000, 3000), (4000, 6000), (900, 6000)],
        ),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert_eq!(components.len(), 1);
    assert!(!fill(&components, (2500, 4500)));
    assert!(!fill(&components, (950, 4500)));
    assert!(fill(&components, (6000, 4500)));
    assert!(fill(&components, (2500, 2000)));
}

#[test]
fn hole_bulging_through_its_shell_is_clipped_not_filled() {
    // Two shared nodes on the shell's east edge with the hole bulging out
    // between them: most of the hole is inside, so it cuts the shell and
    // the bulge fills nothing.
    let ways = [
        rect(Outer, 1, 1000, 1000, 5000, 5000),
        ring(
            Inner,
            2,
            &[(5000, 2000), (5400, 3000), (5000, 4000), (2500, 3000)],
        ),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert_eq!(components.len(), 1);
    assert!(!fill(&components, (4000, 3000)));
    assert!(!fill(&components, (5200, 3000)));
    assert!(fill(&components, (1500, 3000)));
}

#[test]
fn inner_mostly_outside_every_shell_is_promoted() {
    let ways = [
        rect(Outer, 1, 1000, 1000, 5000, 5000),
        rect(Inner, 2, 4500, 2000, 9000, 4000),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 1);
    assert_eq!(components.len(), 2);
    assert!(fill(&components, (8000, 3000)));
    assert!(fill(&components, (4700, 3000)));
}

#[test]
fn relation_with_only_inner_members_emits_nothing() {
    let ways = [
        rect(Inner, 1, 1000, 1000, 5000, 5000),
        rect(Inner, 2, 6000, 6000, 9000, 9000),
    ];
    let (components, stats) = assembled(&ways);
    assert!(components.is_empty());
    assert_eq!(stats.orphan_inners, 0);
}

#[test]
fn nested_outer_ring_touching_its_host_still_fills() {
    let ways = [
        rect(Outer, 1, 1000, 1000, 5500, 5500),
        ring(Outer, 2, &[(1000, 1000), (4500, 2500), (2500, 4500)]),
    ];
    let (components, _) = assembled(&ways);
    assert_eq!(components.len(), 2);
    assert!(fill(&components, (2600, 2600)));
    assert!(fill(&components, (5000, 5000)));
}

#[test]
fn overlapping_outer_rings_sharing_nodes_both_fill() {
    // Relation 73804's shape: an outline and a block mapped as separate
    // closed outers that share nodes and overlap.
    let ways = [
        rect(Outer, 1, 1000, 1000, 5000, 5000),
        ring(
            Outer,
            2,
            &[(1000, 1000), (3000, 1000), (6000, 3000), (3000, 6000)],
        ),
    ];
    let (components, _) = assembled(&ways);
    assert_eq!(components.len(), 2);
    for p in [(2000, 1500), (3500, 3500), (4500, 4800), (5500, 3000)] {
        assert!(fill(&components, p), "{p:?}");
    }
}

#[test]
fn two_loops_at_one_articulation_node_both_fill() {
    // Two overlapping rings, each split into open ways at the shared node
    // J = (1000, 1000) and one private node. The loops are separate blocks,
    // so the overlap is not cancelled.
    let ways = [
        member(Outer, 1, 2, &[(1000, 1000), (5000, 1000), (5000, 5000)]),
        member(Outer, 2, 1, &[(5000, 5000), (1000, 5000), (1000, 1000)]),
        member(Outer, 1, 3, &[(1000, 1000), (3000, 2000), (6000, 2000)]),
        member(Outer, 3, 1, &[(6000, 2000), (6000, 5500), (1000, 1000)]),
    ];
    let (components, _) = assembled(&ways);
    assert!(fill(&components, (4500, 3000)));
    assert!(fill(&components, (2000, 4000)));
    assert!(fill(&components, (5500, 4000)));
}

#[test]
fn composed_component_is_nonzero_fixed_point() {
    let ways = [
        rect(Outer, 1, 1000, 1000, 6000, 6000),
        rect(Inner, 2, 2000, 2000, 5000, 5000),
    ];
    assert_eq!(assembled(&ways).0.len(), 1);
}

#[test]
fn winding_relation_is_refused_and_counted() {
    let ways = [ring(
        Outer,
        1,
        &[
            (-1_350_000_000, 1000),
            (-450_000_000, 2000),
            (1_350_000_000, 3000),
        ],
    )];
    let (components, stats) = assembled(&ways);
    assert!(components.is_empty());
    assert_eq!(stats.winding_relations, 1);
}

#[test]
fn unrepresentable_relation_is_refused_and_counted() {
    // A valid E7 lift spans less than one world, so inject a projected value
    // outside the grid interval at the quantizer boundary.
    let ways = [rect(Outer, 1, 1000, 1000, 5000, 5000)];
    let (components, stats) = super::assemble_with_lift(
        &ways,
        &mut IntEmitScratch::new(),
        super::Pins::Build,
        |cycles| {
            let mut lifted = super::lift::lift_cycles(cycles)?;
            let vertex: Position = (1000, -1000);
            lifted.insert(
                vertex,
                Lifted {
                    lon: 1000,
                    merc: Point::new(30.0, 0.5),
                },
            );
            Some(lifted)
        },
    );
    assert!(components.is_empty());
    assert_eq!(stats.unrepresentable_relations, 1);
}

#[test]
fn seam_relation_identical_for_every_member_order_rotation_and_reversal() {
    let mut ways = [
        ring(
            Outer,
            1,
            &[
                (1_799_994_000, 1000),
                (-1_799_994_000, 1000),
                (-1_799_994_000, 5000),
                (1_799_994_000, 5000),
            ],
        ),
        rect(Inner, 2, 1_799_995_000, 2000, 1_799_999_000, 4000),
    ];
    let expected = storage(&assembled(&ways).0);
    assert!(!expected.is_empty());
    let outer = ways[0].coords[..ways[0].coords.len() - 1].to_vec();
    let inner = ways[1].coords[..ways[1].coords.len() - 1].to_vec();
    let variant = |cycle: &[LatLonE7], start: usize, reverse: bool| {
        let mut coords = cycle.to_vec();
        if reverse {
            coords.reverse();
        }
        coords.rotate_left(start);
        coords.push(coords[0]);
        coords
    };
    for reverse_outer in [false, true] {
        for reverse_inner in [false, true] {
            for a in 0..outer.len() {
                for b in 0..inner.len() {
                    ways[0].coords = variant(&outer, a, reverse_outer);
                    ways[1].coords = variant(&inner, b, reverse_inner);
                    permutations(&mut ways, 0, &mut |members| {
                        assert_eq!(storage(&assembled(members).0), expected);
                    });
                }
            }
        }
    }
}

#[test]
fn relation_pins_keep_seam_sides_distinct() {
    let ways = [
        ring(
            Outer,
            1,
            &[
                (-1_800_000_000, 3000),
                (-1_799_997_000, 1000),
                (-1_799_997_000, 5000),
            ],
        ),
        ring(
            Outer,
            2,
            &[
                (1_800_000_000, 3000),
                (1_799_997_000, 1000),
                (1_799_997_000, 5000),
            ],
        ),
    ];
    let (components, _) = assembled(&ways);
    assert_eq!(components.len(), 2);
    assert!(components.iter().all(|c| c.pins.is_empty()));
}

#[test]
fn skipping_pins_changes_only_the_pins() {
    // Two open members close one ring, so their junctions are pinned.
    let ways = [
        member(Outer, 1, 2, &[(1000, 1000), (5000, 1000), (5000, 5000)]),
        member(Outer, 2, 1, &[(5000, 5000), (1000, 5000), (1000, 1000)]),
        rect(Inner, 3, 2000, 2000, 3000, 3000),
    ];
    let mut scratch = IntEmitScratch::new();
    let (built, _) = assemble_with_lift(&ways, &mut scratch, Pins::Build, lift::lift_cycles);
    let (skipped, _) = assemble_with_lift(&ways, &mut scratch, Pins::Skip, lift::lift_cycles);
    assert!(built.iter().any(|c| !c.pins.is_empty()));
    assert!(skipped.iter().all(|c| c.pins.is_empty()));
    assert_eq!(storage(&built), storage(&skipped));
}

#[test]
fn salvage_is_counted_at_every_discard_site() {
    let ways = [
        member(Outer, 1, 2, &[(1000, 1000)]),
        member(Outer, 1, 2, &[(1000, 1000), (5000, 1000)]),
        member(Outer, 2, 1, &[(5000, 1000), (1000, 1000)]),
        ring(Outer, 10, &[(1000, 2000), (5000, 2000)]),
        rect(Inner, 20, 1000, 2500, 5000, 5000),
        rect(Outer, 30, 6000, 6000, 9000, 9000),
    ];
    let (components, stats) = assembled(&ways);
    // The shell and the promoted orphan.
    assert_eq!(components.len(), 2);
    assert_eq!(
        stats,
        AssemblyStats {
            unclosed_chains: 1,
            degenerate_rings: 1,
            short_members: 1,
            duplicate_members: 1,
            orphan_inners: 1,
            ..Default::default()
        }
    );
    // The winding and unrepresentable discard sites are covered by their
    // own tests, `winding_relation_is_refused_and_counted` and
    // `unrepresentable_relation_is_refused_and_counted`.
}

#[test]
fn way_lift_tie_does_not_wrap() {
    let coords = [
        LatLonE7::new(0, -1_350_000_000),
        LatLonE7::new(0, 450_000_000),
    ];
    let original = coords.map(|p| project_e7(p.lat, p.lon));
    let mut points = original;
    assert!(!lift_way(&coords, &mut points, false).crosses);
    assert_eq!(
        points.map(|p| p.x.to_bits()),
        original.map(|p| p.x.to_bits())
    );
}

fn closed_way_winding(lons: &[i32]) -> i64 {
    let mut coords: Vec<_> = lons.iter().map(|&lon| LatLonE7::new(0, lon)).collect();
    coords.push(coords[0]);
    let mut points: Vec<_> = coords.iter().map(|p| project_e7(p.lat, p.lon)).collect();
    lift_way(&coords, &mut points, true)
        .winding
        .map_or(0, |winding| winding.worlds)
}

// An exact half-world edge keeps its signed delta, so the spelling of a seam
// vertex picks which half-world arc the edge takes, and with it whether the
// ring winds. Reversal negates the winding; the -180 spelling closes.
#[test]
fn closed_way_tie_winding_follows_the_seam_spelling() {
    let east = [0, 1_800_000_000, -900_000_000];
    let west = [0, -1_800_000_000, -900_000_000];
    let reversed = |lons: [i32; 3]| [lons[0], lons[2], lons[1]];
    assert_eq!(closed_way_winding(&east), 1);
    assert_eq!(closed_way_winding(&reversed(east)), -1);
    assert_eq!(closed_way_winding(&west), 0);
    assert_eq!(closed_way_winding(&reversed(west)), 0);
}

// A sloping strip that runs a world and a half east and back is simple on the
// longitude cylinder: each world it climbs further than it is thick. Its lift
// has zero net winding and spans more than a world, and it is the unwrapped
// ring itself, from every source start.
#[test]
fn zero_net_closed_way_lift_spans_more_than_a_world() {
    const DEG: i64 = 10_000_000;
    let unwrapped: Vec<(i64, i64)> = (0..=18)
        .map(|i| (-170 * DEG + i * 30 * DEG, i * 30 * DEG * 5 / 360))
        .chain(
            (0..=18)
                .rev()
                .map(|i| (-170 * DEG + i * 30 * DEG, i * 30 * DEG * 5 / 360 + DEG)),
        )
        .collect();
    #[allow(clippy::cast_possible_truncation)]
    let wrap = |lon: i64| ((lon + 180 * DEG).rem_euclid(360 * DEG) - 180 * DEG) as i32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let expected_x = |lon: i64, lat: i64| {
        let base = project_e7(lat as i32, wrap(lon));
        base.x + ((lon - i64::from(wrap(lon))) / (360 * DEG)) as f64
    };
    let n = unwrapped.len();
    for rotation in 0..n {
        #[allow(clippy::cast_possible_truncation)]
        let mut coords: Vec<_> = (0..n)
            .map(|i| {
                let (lon, lat) = unwrapped[(i + rotation) % n];
                LatLonE7::new(lat as i32, wrap(lon))
            })
            .collect();
        coords.push(coords[0]);
        let mut points: Vec<_> = coords.iter().map(|p| project_e7(p.lat, p.lon)).collect();
        let lift = lift_way(&coords, &mut points, true);
        assert!(lift.crosses);
        assert_eq!(lift.winding, None);
        // The lift anchors on the least (lon, lat) vertex, so it may place
        // the whole ring some whole worlds off the unwrapped construction.
        let (lon0, lat0) = unwrapped[rotation];
        let offset = (points[0].x - expected_x(lon0, lat0)).round();
        for (i, point) in points[..n].iter().enumerate() {
            let (lon, lat) = unwrapped[(i + rotation) % n];
            assert!((point.x - offset - expected_x(lon, lat)).abs() < 1e-12);
        }
        assert_eq!(points[n].x.to_bits(), points[0].x.to_bits());
        assert_eq!(points[n].y.to_bits(), points[0].y.to_bits());
        let (min, max) = points.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
            (lo.min(p.x), hi.max(p.x))
        });
        assert!(max - min > 1.0);
    }
}

#[test]
fn indexed_host_containment_agrees_with_difference() {
    let mut shell: Vec<_> = (0..145)
        .map(|i| (1000 + i * 500, 2000 + (i % 2) * 1000))
        .collect();
    shell.extend([(73_000, 50_000), (1000, 50_000)]);
    let ways = [
        ring(Outer, 1, &shell),
        rect(Inner, 2, 2000, 7000, 7000, 30_000),
        rect(Inner, 3, 15_000, 15_000, 30_000, 30_000),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert_eq!(components.len(), 1);
    assert!(components[0].polygon.outer().len() >= 128);
    assert_eq!(components[0].polygon.holes().len(), 2);
    assert!(fill(&components, (10_000, 10_000)));
    assert!(!fill(&components, (4000, 10_000)));
}

fn long_inner_arc(radius: f64) -> Vec<Xy> {
    let mut points = vec![(200_000, 200_000)];
    for i in 0..=100 {
        let t = std::f64::consts::FRAC_PI_2 * f64::from(i) / 100.0;
        #[allow(clippy::cast_possible_truncation)]
        points.push((
            200_000 + (radius * t.cos()).round() as i32,
            200_000 + (radius * t.sin()).round() as i32,
        ));
    }
    points
}

/// A shell past the short-scan length takes the indexed certificate. The
/// host hypotenuse crosses the inner's bbox without touching the inner.
#[test]
fn long_inner_shell_can_clear_a_host_boundary_through_its_bbox() {
    let ways = [
        ring(
            Outer,
            1,
            &[(100_000, 100_000), (700_000, 100_000), (100_000, 700_000)],
        ),
        ring(Inner, 2, &long_inner_arc(280_000.0)),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert_eq!(components.len(), 1);
    assert_eq!(components[0].polygon.holes().len(), 1);
    assert!(components[0].polygon.holes()[0].len() > 64);
    assert!(!fill(&components, (250_000, 250_000)));
    assert!(fill(&components, (150_000, 150_000)));
}

/// A long shell the host hypotenuse cuts through refuses the certificate
/// and is decided by Difference: the hole is clipped, not filled.
#[test]
fn long_inner_shell_crossing_its_host_is_clipped() {
    let ways = [
        ring(
            Outer,
            1,
            &[(100_000, 100_000), (700_000, 100_000), (100_000, 700_000)],
        ),
        ring(Inner, 2, &long_inner_arc(320_000.0)),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert!(!fill(&components, (250_000, 250_000)));
    assert!(fill(&components, (150_000, 150_000)));
}

#[test]
fn inner_shell_can_clear_a_host_boundary_through_its_bbox() {
    let ways = [
        ring(Outer, 1, &[(1000, 1000), (7000, 1000), (1000, 7000)]),
        ring(Inner, 2, &[(2000, 2000), (5300, 2100), (2100, 5300)]),
    ];
    let (components, stats) = assembled(&ways);
    assert_eq!(stats.orphan_inners, 0);
    assert_eq!(components.len(), 1);
    assert_eq!(components[0].polygon.holes().len(), 1);
    assert!(!fill(&components, (2500, 2500)));
    assert!(fill(&components, (1500, 1500)));
}
