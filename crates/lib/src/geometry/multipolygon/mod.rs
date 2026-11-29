//! Relation assembly selects edges by identity, lifts exact positions, and
//! fills connected role networks by integer parity.
//!
//! Stated limits:
//! - Precondition: member edges meet only at member endpoints, do not
//!   overlap, no member retraces itself, and no two cycles cross on the
//!   aligned lifted Mercator frame, including at a shared node where their
//!   edges alternate. Inputs that violate it still
//!   fill deterministically and independently of member order, but their
//!   inferred roles are unspecified.
//! - In the mixed-role pass, a junction that role continuity does not decide
//!   is split by canonical chain order. Roles are assigned per cycle before
//!   networks form, so that split can change inferred roles and the fill;
//!   parity removes decomposition dependence only within a network.
//! - Outer rings fill by parity only within one parity unit: a member that
//!   closes on itself, or one vertex-biconnected block of walked chains.
//!   Separate units stay separate components, so overlapping or nested
//!   outers both fill. Inside a block the input has lost which chains pair
//!   at a junction, so two overlapping outers split into open ways that
//!   cross at two shared nodes still cancel where they overlap.
//! - Inner cycles sharing an exact E7 position fill together by parity even
//!   when their node ids differ.
//! - Overlapping outers are not merged into one geometry: a hole is cut only
//!   from the outers it is assigned to, and a feature's area counts an
//!   overlap once per outer.
//! - Blank or conflicting cycles take containment depth from one
//!   off-boundary sample on lifted Mercator cycles, before quantization.
//! - World-winding relations and lift groups spanning a world or more are
//!   refused and counted, as are relations with an unrepresentable vertex.
//!   A refused relation is absent from every relation-fed layer.

mod graph;
mod label;
mod lift;
mod region;

use crate::geometry::poly::IntEmitScratch;
use crate::geometry::poly::frame::{Base, grid::Grid};
use crate::geometry::poly::polygon::{Normalized, PinSet, Polygon};
use crate::node_index::LatLonE7;
use crate::tiling::MAX_ZOOM;

pub(crate) use label::{RelationPolygon, relation_label_point};
pub(crate) use lift::{lift_way, unroll_winding};

pub(crate) const GRID: Grid<MAX_ZOOM> = Grid::new();
pub(crate) const WORLD_BASE: i64 = Grid::<MAX_ZOOM>::SCALE;
#[allow(clippy::cast_precision_loss)]
const SCALE: f64 = WORLD_BASE as f64;

#[derive(Clone, Copy, Debug, PartialOrd, Ord, PartialEq, Eq, Hash)]
pub(crate) enum MemberRole {
    Outer,
    Inner,
    Blank,
}

pub(crate) struct MemberWay {
    pub(crate) role: MemberRole,
    pub(crate) first_ref: i64,
    pub(crate) last_ref: i64,
    pub(crate) coords: Vec<LatLonE7>,
}

pub(crate) type BasePolygon = Polygon<Base<MAX_ZOOM>, Normalized>;
pub(crate) type BasePins = PinSet<Base<MAX_ZOOM>>;

pub(crate) struct Component {
    pub(crate) polygon: BasePolygon,
    pub(crate) pins: BasePins,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AssemblyStats {
    /// Member edges still unrecovered after the mixed-role pass.
    unclosed_chains: u64,
    degenerate_rings: u64,
    short_members: u64,
    orphan_inners: u64,
    duplicate_members: u64,
    winding_relations: u64,
    unrepresentable_relations: u64,
}

impl AssemblyStats {
    fn publish(self) {
        use crate::telemetry::MULTIPOLYGON;
        use std::sync::atomic::Ordering::Relaxed;
        for (counter, value) in [
            (&MULTIPOLYGON.unclosed_chains, self.unclosed_chains),
            (&MULTIPOLYGON.degenerate_rings, self.degenerate_rings),
            (&MULTIPOLYGON.short_members, self.short_members),
            (&MULTIPOLYGON.orphan_inners, self.orphan_inners),
            (&MULTIPOLYGON.duplicate_members, self.duplicate_members),
            (&MULTIPOLYGON.winding_relations, self.winding_relations),
            (
                &MULTIPOLYGON.unrepresentable_relations,
                self.unrepresentable_relations,
            ),
        ] {
            if value != 0 {
                counter.fetch_add(value, Relaxed);
            }
        }
    }
}

/// Whether assembly computes the shared-vertex pins. Only polygon fill reads
/// them; a relation whose every consumer is a label point skips the pass
/// and its components carry empty pin sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pins {
    Build,
    Skip,
}

pub(crate) fn assemble(
    members: &[MemberWay],
    scratch: &mut IntEmitScratch,
    pins: Pins,
) -> Vec<Component> {
    let (components, stats) = assemble_with_lift(members, scratch, pins, lift::lift_cycles);
    stats.publish();
    components
}

#[cfg(test)]
fn assemble_with_stats(
    members: &[MemberWay],
    scratch: &mut IntEmitScratch,
) -> (Vec<Component>, AssemblyStats) {
    assemble_with_lift(members, scratch, Pins::Build, lift::lift_cycles)
}

fn assemble_with_lift(
    members: &[MemberWay],
    scratch: &mut IntEmitScratch,
    pins: Pins,
    lift: impl FnOnce(&[graph::Cycle]) -> Option<lift::LiftedVertices>,
) -> (Vec<Component>, AssemblyStats) {
    let mut stats = AssemblyStats::default();
    let cycles = graph::select(members, &mut stats);
    let Some(lifted) = lift(&cycles) else {
        stats.winding_relations += 1;
        return (Vec::new(), stats);
    };
    let orphans_before = stats.orphan_inners;
    let components = match region::assemble(cycles, &lifted, members, pins, scratch, &mut stats) {
        Ok(components) => components,
        Err(_) => {
            // A refused relation promotes nothing, so its partial orphan
            // count is not a loss to report.
            stats.orphan_inners = orphans_before;
            stats.unrepresentable_relations += 1;
            Vec::new()
        }
    };
    (components, stats)
}

#[cfg(test)]
mod tests;
