//! Select edges by endpoint identity before decomposing the even graph.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use super::lift::{Position, position};
use super::{AssemblyStats, MemberRole, MemberWay};

type Vertex = (Position, i64);

pub(super) struct Cycle {
    pub(super) points: Vec<Position>,
    pub(super) role: MemberRole,
    /// Parity unit of the cycle when it resolves to an outer. A member that
    /// closes on itself is a ring the mapper drew and is a unit alone. A
    /// walked cycle shares its unit with every cycle of the same
    /// vertex-biconnected block of its pass's chain graph: inside a block
    /// the pairing of chains at a junction is the walk's choice, so only
    /// parity over the block is independent of it. Two loops meeting at
    /// one articulation node are separate blocks and keep their pairing.
    pub(super) unit: usize,
}

struct Member {
    points: Vec<Position>,
    refs: (i64, i64),
    role: MemberRole,
}

#[hotpath::measure]
pub(super) fn select(input: &[MemberWay], stats: &mut AssemblyStats) -> Vec<Cycle> {
    let mut unique = BTreeMap::new();
    for member in input {
        let mut points: Vec<_> = member.coords.iter().copied().map(position).collect();
        points.dedup();
        if points.len() < 2 {
            stats.short_members += 1;
            continue;
        }
        let mut refs = (member.first_ref, member.last_ref);
        if points
            .iter()
            .cmp(points.iter().rev())
            .then(refs.0.cmp(&refs.1))
            .is_gt()
        {
            points.reverse();
            refs = (refs.1, refs.0);
        }
        let role = role_bit(member.role);
        unique
            .entry((points, refs))
            .and_modify(|bits| {
                *bits |= role;
                stats.duplicate_members += 1;
            })
            .or_insert(role);
    }
    let members: Vec<_> = unique
        .into_iter()
        .map(|((points, refs), bits)| Member {
            points,
            refs,
            role: agreed_role(bits),
        })
        .collect();
    let mut pending = vec![true; members.len()];
    let mut cycles = Vec::new();
    let mut units = 0;
    for by_id in [true, false] {
        for role in [MemberRole::Outer, MemberRole::Inner] {
            run_pass(
                &members,
                &mut pending,
                Some(role),
                by_id,
                &mut units,
                &mut cycles,
            );
        }
    }
    run_pass(&members, &mut pending, None, false, &mut units, &mut cycles);
    stats.unclosed_chains = pending.into_iter().filter(|&edge| edge).count() as u64;
    cycles.retain(|cycle| {
        let first = cycle.points[0];
        let has_three = cycle
            .points
            .iter()
            .find(|&&p| p != first)
            .is_some_and(|&second| cycle.points.iter().any(|&p| p != first && p != second));
        if !has_three {
            stats.degenerate_rings += 1;
            return false;
        }
        true
    });
    cycles
}

fn role_bit(role: MemberRole) -> u8 {
    match role {
        MemberRole::Outer => 1,
        MemberRole::Inner => 2,
        MemberRole::Blank => 0,
    }
}

fn agreed_role(bits: u8) -> MemberRole {
    match bits {
        1 => MemberRole::Outer,
        2 => MemberRole::Inner,
        _ => MemberRole::Blank,
    }
}

type Adjacency = BTreeMap<Vertex, BTreeSet<usize>>;

fn run_pass(
    members: &[Member],
    pending: &mut [bool],
    role: Option<MemberRole>,
    by_id: bool,
    units: &mut usize,
    cycles: &mut Vec<Cycle>,
) {
    let mut adj = Adjacency::new();
    let endpoints: Vec<_> = members
        .iter()
        .map(|member| {
            let (first, last) = if by_id { member.refs } else { (0, 0) };
            [
                (member.points[0], first),
                (*member.points.last().expect("member endpoint"), last),
            ]
        })
        .collect();
    for (edge, (member, &[a, b])) in members.iter().zip(&endpoints).enumerate() {
        if !pending[edge] || role.is_some_and(|role| role != member.role) {
            continue;
        }
        if a == b {
            cycles.push(Cycle {
                points: member.points[..member.points.len() - 1].to_vec(),
                role: member.role,
                unit: *units,
            });
            *units += 1;
            pending[edge] = false;
        } else {
            adj.entry(a).or_default().insert(edge);
            adj.entry(b).or_default().insert(edge);
        }
    }
    // Edges removed from this pass remain pending for the next pass.
    loop {
        prune_leaves(&mut adj, &endpoints);
        for edge in bridges(&adj, &endpoints) {
            remove_edge(&mut adj, &endpoints, edge);
        }
        let chains = contract(&adj, &endpoints, members);
        let drop = odd_remainder(&adj, &chains);
        if drop.is_empty() {
            let (blocks, count) = blocks(&chains);
            walk(&chains, &blocks, *units, role.is_none(), pending, cycles);
            *units += count;
            break;
        }
        for edge in drop {
            remove_edge(&mut adj, &endpoints, edge);
        }
    }
}

fn other(endpoints: &[[Vertex; 2]], edge: usize, at: Vertex) -> Vertex {
    let [a, b] = endpoints[edge];
    if a == at { b } else { a }
}

fn remove_edge(adj: &mut Adjacency, endpoints: &[[Vertex; 2]], edge: usize) {
    for at in endpoints[edge] {
        adj.get_mut(&at).expect("edge endpoint").remove(&edge);
    }
}

fn prune_leaves(adj: &mut Adjacency, endpoints: &[[Vertex; 2]]) {
    let mut leaves: Vec<_> = adj
        .iter()
        .filter_map(|(&at, edges)| (edges.len() == 1).then_some(at))
        .collect();
    while let Some(at) = leaves.pop() {
        let Some(&edge) = adj[&at].first() else {
            continue;
        };
        remove_edge(adj, endpoints, edge);
        let next = other(endpoints, edge, at);
        if adj[&next].len() == 1 {
            leaves.push(next);
        }
    }
}

fn bridges(adj: &Adjacency, endpoints: &[[Vertex; 2]]) -> Vec<usize> {
    struct Frame<'a> {
        at: Vertex,
        parent_edge: Option<usize>,
        outgoing: std::collections::btree_set::Iter<'a, usize>,
        low: usize,
    }
    let mut result = Vec::new();
    let mut visited = BTreeMap::new();
    let mut time = 0;
    for (&root, edges) in adj {
        if edges.is_empty() || visited.contains_key(&root) {
            continue;
        }
        visited.insert(root, time);
        let mut stack = vec![Frame {
            at: root,
            parent_edge: None,
            outgoing: edges.iter(),
            low: time,
        }];
        time += 1;
        while let Some(frame) = stack.last_mut() {
            if let Some(&edge) = frame.outgoing.next() {
                if Some(edge) == frame.parent_edge {
                    continue;
                }
                let next = other(endpoints, edge, frame.at);
                if let Some(&seen) = visited.get(&next) {
                    frame.low = frame.low.min(seen);
                } else {
                    visited.insert(next, time);
                    stack.push(Frame {
                        at: next,
                        parent_edge: Some(edge),
                        outgoing: adj[&next].iter(),
                        low: time,
                    });
                    time += 1;
                }
            } else {
                let done = stack.pop().expect("active DFS frame");
                if let Some(parent) = stack.last_mut() {
                    if done.low > visited[&parent.at] {
                        result.push(done.parent_edge.expect("DFS tree edge"));
                    }
                    parent.low = parent.low.min(done.low);
                }
            }
        }
    }
    result
}

struct Chain {
    points: Vec<Position>,
    vertices: Vec<Vertex>,
    roles: Vec<MemberRole>,
    edges: Vec<usize>,
}

impl Chain {
    fn ends(&self) -> [Vertex; 2] {
        [
            self.vertices[0],
            *self.vertices.last().expect("chain endpoint"),
        ]
    }

    fn compare(&self, other: &Self) -> Ordering {
        (&self.points, &self.vertices, &self.roles).cmp(&(
            &other.points,
            &other.vertices,
            &other.roles,
        ))
    }
}

fn contract(adj: &Adjacency, endpoints: &[[Vertex; 2]], members: &[Member]) -> Vec<Chain> {
    let mut used = vec![false; members.len()];
    let mut chains = Vec::new();
    // First contract paths from junctions, then visit isolated degree-2 cycles.
    for (&start, outgoing) in adj
        .iter()
        .filter(|(_, edges)| edges.len() != 2)
        .chain(adj.iter().filter(|(_, edges)| edges.len() == 2))
    {
        for &first in outgoing {
            if used[first] {
                continue;
            }
            let mut chain = Chain {
                points: vec![start.0],
                vertices: vec![start],
                roles: Vec::new(),
                edges: Vec::new(),
            };
            let mut at = start;
            let mut edge = first;
            loop {
                used[edge] = true;
                let member = &members[edge];
                if at == endpoints[edge][0] {
                    chain.points.extend(member.points.iter().skip(1));
                } else {
                    chain.points.extend(member.points.iter().rev().skip(1));
                }
                chain.roles.push(member.role);
                chain.edges.push(edge);
                at = other(endpoints, edge, at);
                chain.vertices.push(at);
                if at == start || adj[&at].len() != 2 {
                    break;
                }
                edge = *adj[&at]
                    .iter()
                    .find(|&&next| next != edge)
                    .expect("degree-2 continuation");
            }
            let order = chain
                .points
                .iter()
                .cmp(chain.points.iter().rev())
                .then_with(|| chain.vertices.iter().cmp(chain.vertices.iter().rev()))
                .then_with(|| chain.roles.iter().cmp(chain.roles.iter().rev()));
            if order.is_gt() {
                chain.points.reverse();
                chain.vertices.reverse();
                chain.roles.reverse();
                chain.edges.reverse();
            }
            chains.push(chain);
        }
    }
    chains.sort_unstable_by(Chain::compare);
    chains
}

fn odd_remainder(adj: &Adjacency, chains: &[Chain]) -> Vec<usize> {
    let mut odd: BTreeSet<_> = adj
        .iter()
        .filter_map(|(&at, edges)| (edges.len() % 2 != 0).then_some(at))
        .collect();
    // A loop chain adds two to its vertex's degree, so dropping one cannot
    // fix parity: only non-loop chains are candidates. `incident` holds the
    // live candidates per vertex and `both_odd` the live candidates whose
    // ends are both odd, so each step costs the degree of the two touched
    // vertices instead of a scan over every chain. Picking the highest
    // index keeps the selection identical to a reverse scan.
    let mut incident: BTreeMap<Vertex, BTreeSet<usize>> = BTreeMap::new();
    let mut both_odd = BTreeSet::new();
    for (index, chain) in chains.iter().enumerate() {
        let [a, b] = chain.ends();
        if a == b {
            continue;
        }
        incident.entry(a).or_default().insert(index);
        incident.entry(b).or_default().insert(index);
        if odd.contains(&a) && odd.contains(&b) {
            both_odd.insert(index);
        }
    }
    let mut edges = Vec::new();
    while let Some(&smallest) = odd.first() {
        let index = both_odd
            .last()
            .or_else(|| incident.get(&smallest).and_then(BTreeSet::last))
            .copied()
            .expect("an odd vertex has an incident non-loop chain");
        let chain = &chains[index];
        edges.extend(&chain.edges);
        both_odd.remove(&index);
        let ends = chain.ends();
        for at in ends {
            incident.get_mut(&at).expect("candidate end").remove(&index);
            if !odd.remove(&at) {
                odd.insert(at);
            }
        }
        for at in ends {
            for &other in &incident[&at] {
                let [a, b] = chains[other].ends();
                if odd.contains(&a) && odd.contains(&b) {
                    both_odd.insert(other);
                } else {
                    both_odd.remove(&other);
                }
            }
        }
    }
    edges
}

/// Vertex-biconnected blocks of the contracted chain multigraph: the block
/// index of every chain and the block count. A loop chain is a block alone,
/// and parallel chains between two vertices share one.
fn blocks(chains: &[Chain]) -> (Vec<usize>, usize) {
    struct Frame {
        at: Vertex,
        parent_edge: Option<usize>,
        next: usize,
    }
    let mut block = vec![usize::MAX; chains.len()];
    let mut count = 0;
    let mut adj: BTreeMap<Vertex, Vec<usize>> = BTreeMap::new();
    for (index, chain) in chains.iter().enumerate() {
        let [a, b] = chain.ends();
        if a == b {
            block[index] = count;
            count += 1;
        } else {
            adj.entry(a).or_default().push(index);
            adj.entry(b).or_default().push(index);
        }
    }
    let mut disc: BTreeMap<Vertex, usize> = BTreeMap::new();
    let mut low: BTreeMap<Vertex, usize> = BTreeMap::new();
    let mut edges = Vec::new();
    for &root in adj.keys() {
        if disc.contains_key(&root) {
            continue;
        }
        disc.insert(root, disc.len());
        low.insert(root, disc[&root]);
        let mut stack = vec![Frame {
            at: root,
            parent_edge: None,
            next: 0,
        }];
        while let Some(frame) = stack.last_mut() {
            let at = frame.at;
            if let Some(&edge) = adj[&at].get(frame.next) {
                frame.next += 1;
                if Some(edge) == frame.parent_edge {
                    continue;
                }
                let [a, b] = chains[edge].ends();
                let next = if a == at { b } else { a };
                if let Some(&seen) = disc.get(&next) {
                    if seen < disc[&at] {
                        edges.push(edge);
                        let entry = low.get_mut(&at).expect("visited vertex");
                        *entry = (*entry).min(seen);
                    }
                } else {
                    edges.push(edge);
                    let time = disc.len();
                    disc.insert(next, time);
                    low.insert(next, time);
                    stack.push(Frame {
                        at: next,
                        parent_edge: Some(edge),
                        next: 0,
                    });
                }
            } else {
                let done = stack.pop().expect("active DFS frame");
                let Some(parent) = stack.last() else {
                    continue;
                };
                let done_low = low[&done.at];
                let entry = low.get_mut(&parent.at).expect("visited vertex");
                *entry = (*entry).min(done_low);
                if done_low >= disc[&parent.at] {
                    let tree_edge = done.parent_edge.expect("DFS tree edge");
                    while let Some(edge) = edges.pop() {
                        block[edge] = count;
                        if edge == tree_edge {
                            break;
                        }
                    }
                    count += 1;
                }
            }
        }
    }
    (block, count)
}

fn walk(
    chains: &[Chain],
    blocks: &[usize],
    base: usize,
    mixed: bool,
    pending: &mut [bool],
    cycles: &mut Vec<Cycle>,
) {
    let mut adj = Adjacency::new();
    let mut unused: BTreeSet<_> = (0..chains.len()).collect();
    for (edge, chain) in chains.iter().enumerate() {
        for at in chain.ends() {
            adj.entry(at).or_default().insert(edge);
        }
    }
    while let Some(&first) = unused.first() {
        let start = chains[first].ends()[0];
        let mut path = Vec::new();
        let mut positions = BTreeMap::from([(start, 0)]);
        let mut edge = first;
        let mut reverse = false;
        loop {
            let chain = &chains[edge];
            let [a, b] = chain.ends();
            let next = if reverse { a } else { b };
            let arrival = if reverse {
                chain.roles[0]
            } else {
                *chain.roles.last().expect("chain role")
            };
            unused.remove(&edge);
            adj.get_mut(&a).expect("walk endpoint").remove(&edge);
            adj.get_mut(&b).expect("walk endpoint").remove(&edge);
            for &member in &chain.edges {
                pending[member] = false;
            }
            path.push((edge, reverse));
            if let Some(split) = positions.get(&next).copied() {
                let mut points = Vec::new();
                let mut roles = 0;
                // A simple cycle lies inside one block.
                let unit = base + blocks[path[split].0];
                for (edge, reverse) in path.drain(split..) {
                    let chain = &chains[edge];
                    if reverse {
                        points.extend(chain.points.iter().rev().take(chain.points.len() - 1));
                    } else {
                        points.extend(&chain.points[..chain.points.len() - 1]);
                    }
                    for &role in &chain.roles {
                        roles |= role_bit(role);
                    }
                }
                positions.retain(|_, index| *index <= split);
                cycles.push(Cycle {
                    points,
                    role: agreed_role(roles),
                    unit,
                });
            } else {
                positions.insert(next, path.len());
            }
            if next == start {
                break;
            }
            let at = next;
            let outgoing = &adj[&at];
            (edge, reverse) = if mixed && arrival != MemberRole::Blank {
                outgoing.iter().find_map(|&candidate| {
                    let chain = &chains[candidate];
                    let [a, b] = chain.ends();
                    if a == at && chain.roles[0] == arrival {
                        Some((candidate, false))
                    } else if b == at && chain.roles.last() == Some(&arrival) {
                        Some((candidate, true))
                    } else {
                        None
                    }
                })
            } else {
                None
            }
            .or_else(|| {
                outgoing
                    .first()
                    .map(|&edge| (edge, chains[edge].ends()[0] != at))
            })
            .expect("even graph walk");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_position_chains_use_the_pass_one_node_keys() {
        let a = ((1000, 1000), 1);
        let b = ((5000, 1000), 2);
        let mid = (3000, 2000);
        let vertices = [
            [a, (mid, 4)],
            [(mid, 4), b],
            [a, (mid, 3)],
            [(mid, 3), b],
            [a, b],
        ];
        let mut adj = Adjacency::new();
        let members: Vec<_> = vertices
            .iter()
            .enumerate()
            .map(|(id, &[from, to])| {
                adj.entry(from).or_default().insert(id);
                adj.entry(to).or_default().insert(id);
                Member {
                    points: if id == 4 {
                        vec![a.0, (3000, 1000), b.0]
                    } else {
                        vec![from.0, to.0]
                    },
                    refs: (from.1, to.1),
                    role: MemberRole::Outer,
                }
            })
            .collect();
        let chains = contract(&adj, &vertices, &members);

        assert_eq!(chains[1].points, chains[2].points);
        assert_eq!(chains[1].vertices[1].1, 3);
        assert_eq!(chains[2].vertices[1].1, 4);
        assert_eq!(odd_remainder(&adj, &chains), [0, 1]);
    }
}
