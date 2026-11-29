//! Way plans: per-block membership and DP pin resolution, built inside each
//! way task before its ways are processed.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::way_index::WayId;
use pbfhogg::{Element, PrimitiveBlock};

use super::extent::CoordinateExtent;

/// Where membership information is supplied for this run.
#[derive(Clone, Copy)]
pub(super) enum MemberSource {
    /// Header declares pbfhogg.WayMembers-v1: every way block carries a bitmap.
    Injected,
    /// The relation prepass's `needed_ways` set.
    Plan,
}

/// Per-block membership input used when constructing way plans.
pub(in crate::pipeline) enum MembersForBlock<'a> {
    Bitmap(&'a [u8]),
    Set(&'a FxHashSet<i64>),
}

/// Where DP pins come from for this run.
#[derive(Clone, Copy)]
pub(in crate::pipeline) enum PinSource {
    /// Header declares pbfhogg.SharedNodePins-v1: read Way field 20.
    Injected,
    /// Count shared refs within each primitive block.
    BlockLocal,
}

pub(super) fn member_bit(bitmap: &[u8], i: usize) -> bool {
    let byte = bitmap
        .get(i / 8)
        .expect("validated way-members bitmap shorter than decoded way count");
    byte & (1 << (i % 8)) != 0
}

pub(super) fn fill_mask_from_pin_bitmap(bitmap: &[u8], mask: &mut [bool]) {
    for (i, pinned) in mask.iter_mut().enumerate() {
        *pinned = bitmap[i / 8] & (1 << (i % 8)) != 0;
    }
}

pub(in crate::pipeline) struct WayPlan {
    pub(in crate::pipeline) way_id: WayId,
    pub(in crate::pipeline) node_refs: Vec<i64>,
    /// Whether this way is a member of a shortbread-matched multipolygon/
    /// boundary relation, resolved once at plan build from the bitmap or the
    /// relation plan's `needed_ways` set.
    pub(in crate::pipeline) is_member: bool,
}

/// One block's DP pin input, built with its plans and held for the block.
pub(in crate::pipeline) enum BlockPins {
    /// Each way carries its own pin bitmap (Way field 20).
    Injected,
    /// The node ids occurring at least twice across the block's ways'
    /// `shared_scan_slice`s. A vertex is pinned when its id is in the set.
    ///
    /// Membership by id over the whole block is exactly the per-way rule:
    /// a way's resolved refs are a subsequence of its refs, and the id set
    /// of its scan slice equals the id set of its refs (the slice drops only
    /// a closed ring's closing ref, the same id as its first). So no per-way
    /// list is built; an earlier per-way list deduped with a linear scan and
    /// was then rebuilt into a hash set per long way, both only to answer
    /// this membership.
    BlockLocal(FxHashSet<i64>),
}

impl BlockPins {
    /// Retained bytes, for the task's admission charge. Coarse on purpose:
    /// 16 bytes per usable slot over-covers the table's i64 slots, control
    /// bytes and spare buckets.
    fn estimate_bytes(&self) -> usize {
        match self {
            Self::Injected => 0,
            Self::BlockLocal(shared) => shared.capacity() * 16,
        }
    }
}

pub(in crate::pipeline) struct BlockWayPlans {
    pub(in crate::pipeline) plans: Vec<WayPlan>,
    pub(in crate::pipeline) marked: u64,
    pub(in crate::pipeline) location_extent: CoordinateExtent,
    pub(in crate::pipeline) pins: BlockPins,
}

impl BlockWayPlans {
    pub(super) fn estimate_bytes(&self) -> usize {
        self.plans
            .iter()
            .map(|p| std::mem::size_of::<WayPlan>() + p.node_refs.len() * 8)
            .sum::<usize>()
            + self.pins.estimate_bytes()
    }
}

pub(in crate::pipeline) fn build_way_plans(
    block: &PrimitiveBlock,
    members: &MembersForBlock<'_>,
    pins: PinSource,
    locations_on_ways: bool,
) -> BlockWayPlans {
    let mut way_pos = 0usize;
    let mut marked = 0u64;
    let mut location_extent = CoordinateExtent::default();
    let plans: Vec<WayPlan> = block
        .elements()
        .filter_map(|element| {
            let Element::Way(way) = element else {
                return None;
            };
            // Emit a plan for EVERY way element (even one with zero node refs).
            // The task loop zips this list positionally against the block's
            // ways; dropping any way here would shift every following plan
            // onto the wrong way. Empty-ref ways resolve to empty coords and
            // are dropped inside `process_planned_way_into`.
            let way_id = way.id();
            let is_member = match members {
                MembersForBlock::Bitmap(bitmap) => member_bit(bitmap, way_pos),
                MembersForBlock::Set(needed_ways) => needed_ways.contains(&way_id),
            };
            // Enriched PBFs may omit untagged node elements, so the inline way
            // coordinates must also bound the extract independently of tags.
            if locations_on_ways {
                for location in way.node_locations() {
                    location_extent.include(location.decimicro_lat(), location.decimicro_lon());
                }
            }
            way_pos += 1;
            marked += u64::from(is_member);
            Some(WayPlan {
                way_id: WayId::new(way_id),
                node_refs: way.refs().collect(),
                is_member,
            })
        })
        .collect();

    // Counted over every plan, before any tag, membership or coordinate
    // filtering: a way the worker later skips still makes a junction.
    let pins = match pins {
        PinSource::Injected => BlockPins::Injected,
        PinSource::BlockLocal => BlockPins::BlockLocal(shared_block_nodes(
            plans.iter().map(|p| p.node_refs.as_slice()),
        )),
    };
    BlockWayPlans {
        plans,
        marked,
        location_extent,
        pins,
    }
}

/// The node refs of a way that participate in shared-junction detection.
///
/// For a closed ring the duplicated closing vertex is dropped (it is the same
/// node as the first). For an open line ALL nodes count, endpoints included -
/// shared endpoints are where ways connect and must be pinned so DP
/// simplification does not move them to different positions in each way
/// (which creates visible gaps at junctions). Two-ref ways count too: their
/// own endpoints are always kept, but a short connector ending on another
/// way's interior must pin that vertex there. This is the occurrence rule
/// pbfhogg's injected pins use, restricted to one block.
fn shared_scan_slice(node_refs: &[i64]) -> &[i64] {
    let is_closed = node_refs.len() >= 4 && node_refs.first() == node_refs.last();
    if is_closed {
        &node_refs[..node_refs.len() - 1]
    } else {
        node_refs
    }
}

/// The node ids occurring at least twice across the ways' scan slices.
///
/// This preserves common junction vertices during DP simplification without
/// global topology indexing. Block-local detection catches most local road
/// intersections because OSM PBF primitive blocks are spatially clustered.
/// Limitation: cross-block shared nodes are intentionally not detected here.
/// Occurrences count, so a non-closing ref repeated within one way pins too.
fn shared_block_nodes<'a>(ways: impl Iterator<Item = &'a [i64]>) -> FxHashSet<i64> {
    let mut counts: FxHashMap<i64, u8> = FxHashMap::default();
    for refs in ways {
        for &node_id in shared_scan_slice(refs) {
            counts
                .entry(node_id)
                .and_modify(|c| *c = c.saturating_add(1))
                .or_insert(1);
        }
    }
    // A fresh set, not the count map retained: the map's table is sized for
    // every distinct id of the block and would outlive this call.
    counts
        .into_iter()
        .filter(|&(_, c)| c >= 2)
        .map(|(id, _)| id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        BlockPins, MembersForBlock, PinSource, build_way_plans, fill_mask_from_pin_bitmap,
        member_bit, shared_block_nodes,
    };
    use crate::test_support::way_block_for_members;

    #[test]
    fn member_bit_is_lsb_first() {
        let bitmap = [0b0000_0101, 0b0000_0001];
        assert!(member_bit(&bitmap, 0));
        assert!(!member_bit(&bitmap, 1));
        assert!(member_bit(&bitmap, 2));
        assert!(!member_bit(&bitmap, 3));
        assert!(member_bit(&bitmap, 8));
    }

    #[test]
    fn pin_bitmap_mask_is_lsb_first_across_bytes() {
        let mut mask = vec![false; 10];
        fill_mask_from_pin_bitmap(&[0b0000_0101, 0b0000_0010], &mut mask);
        assert_eq!(
            mask,
            [
                true, false, true, false, false, false, false, false, false, true
            ]
        );

        let mut zeroes = vec![true; 5];
        fill_mask_from_pin_bitmap(&[0], &mut zeroes);
        assert_eq!(zeroes, [false; 5]);
    }

    #[test]
    fn build_way_plans_bitmap_arm_marks_positionally() {
        let three = way_block_for_members(&[10, 11, 12]);
        let built = build_way_plans(
            &three,
            &MembersForBlock::Bitmap(&[0x05]),
            PinSource::BlockLocal,
            true,
        );
        assert_eq!(built.marked, 2);
        let extent = built.location_extent;
        assert_eq!(extent.min_lat_e7, 590_000_000);
        assert_eq!(extent.max_lat_e7, 590_000_100);
        assert_eq!(extent.min_lon_e7, 100_000_000);
        assert_eq!(extent.max_lon_e7, 100_000_100);
        assert_eq!(
            built
                .plans
                .iter()
                .map(|plan| plan.is_member)
                .collect::<Vec<_>>(),
            [true, false, true]
        );

        let nine = way_block_for_members(&(1..=9).collect::<Vec<_>>());
        let built = build_way_plans(
            &nine,
            &MembersForBlock::Bitmap(&[0, 1]),
            PinSource::BlockLocal,
            true,
        );
        assert_eq!(built.marked, 1);
        assert_eq!(
            built
                .plans
                .iter()
                .map(|plan| plan.is_member)
                .collect::<Vec<_>>(),
            [false, false, false, false, false, false, false, false, true]
        );
    }

    #[test]
    fn bitmap_and_set_arms_agree() {
        let block = way_block_for_members(&[10, 11, 12]);
        let expected: rustc_hash::FxHashSet<i64> = [11].into_iter().collect();
        let bitmap = build_way_plans(
            &block,
            &MembersForBlock::Bitmap(&[0x02]),
            PinSource::BlockLocal,
            true,
        );
        let set = build_way_plans(
            &block,
            &MembersForBlock::Set(&expected),
            PinSource::BlockLocal,
            true,
        );
        assert_eq!(
            bitmap
                .plans
                .iter()
                .map(|plan| plan.is_member)
                .collect::<Vec<_>>(),
            set.plans
                .iter()
                .map(|plan| plan.is_member)
                .collect::<Vec<_>>()
        );
        let (BlockPins::BlockLocal(a), BlockPins::BlockLocal(b)) = (&bitmap.pins, &set.pins) else {
            panic!("block-local pin source must build a block-local set");
        };
        assert_eq!(a, b);
        let injected = build_way_plans(
            &block,
            &MembersForBlock::Set(&expected),
            PinSource::Injected,
            true,
        );
        assert!(matches!(injected.pins, BlockPins::Injected));
    }

    fn shared(ways: &[&[i64]]) -> Vec<i64> {
        let mut ids: Vec<i64> = shared_block_nodes(ways.iter().copied())
            .into_iter()
            .collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn block_shared_nodes_are_the_refs_occurring_twice() {
        // A two-ref connector counts: it pins the node it shares.
        assert_eq!(
            shared(&[&[10, 20, 30], &[99, 20, 88], &[88, 777]]),
            [20, 88]
        );
        // A non-closing ref repeated within one way counts twice.
        assert_eq!(shared(&[&[1, 2, 3, 2, 4]]), [2]);
    }

    #[test]
    fn block_shared_nodes_skip_the_closing_ref_of_a_ring() {
        assert!(shared(&[&[1, 2, 3, 4, 1]]).is_empty());
        assert_eq!(shared(&[&[1, 2, 3, 4, 1], &[3, 4, 5, 6, 3]]), [3, 4]);
        // Under four refs a first-equals-last way is no ring: both count.
        assert_eq!(shared(&[&[1, 2, 1]]), [1]);
    }

    #[test]
    fn block_shared_nodes_do_not_see_cross_block_junctions() {
        assert!(shared(&[&[1, 20, 2]]).is_empty());
        assert!(shared(&[&[3, 20, 4]]).is_empty());
        assert_eq!(shared(&[&[1, 20, 2], &[3, 20, 4]]), [20]);
    }
}
