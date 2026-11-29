//! Way plans: per-block membership and DP pin resolution, built inside each
//! way task before its ways are processed.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::way_index::WayId;
use pbfhogg::PrimitiveBlock;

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

impl MembersForBlock<'_> {
    /// Whether the way at position `pos` among the block's ways, with id
    /// `way_id`, is a relation member. The bitmap is positional, so the
    /// caller advances `pos` for every way, empty and skipped ones included.
    pub(in crate::pipeline) fn is_member(&self, pos: usize, way_id: i64) -> bool {
        match self {
            Self::Bitmap(bitmap) => member_bit(bitmap, pos),
            Self::Set(needed_ways) => needed_ways.contains(&way_id),
        }
    }
}

/// One way's per-way inputs, built in the way task's single walk over the
/// block immediately before the way is processed. The refs borrow the
/// task's scratch, so nothing per way outlives its processing: an earlier
/// shape built a plan with an owned ref vector for every way of the block
/// in a separate walk, decoding every inline location there for the extent
/// and again when the way was processed.
pub(in crate::pipeline) struct WayPlan<'r> {
    pub(in crate::pipeline) way_id: WayId,
    pub(in crate::pipeline) node_refs: &'r [i64],
    /// Whether this way is a member of a shortbread-matched multipolygon/
    /// boundary relation, from the bitmap or the relation plan's
    /// `needed_ways` set.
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
    pub(in crate::pipeline) fn estimate_bytes(&self) -> usize {
        match self {
            Self::Injected => 0,
            Self::BlockLocal(shared) => shared.capacity() * 16,
        }
    }
}

/// The block's DP pin input, built before any of its ways is processed.
///
/// Block-local pins count over every way of the block, before any tag,
/// membership or coordinate filtering: a way the task later skips still
/// makes a junction. Refs decode into `scratch`, reused per way, so the
/// pre-pass retains only the shared set. Injected pins need no pre-pass.
/// The way subsequence is the same `run_way_task` walks; a foreign element
/// there fails the block before anything this set decided is shipped.
pub(in crate::pipeline) fn block_pins(
    block: &PrimitiveBlock,
    source: PinSource,
    scratch: &mut Vec<i64>,
) -> BlockPins {
    match source {
        PinSource::Injected => BlockPins::Injected,
        PinSource::BlockLocal => {
            let mut counts = FxHashMap::default();
            for way in block.groups().flat_map(|group| group.ways()) {
                scratch.clear();
                scratch.extend(way.refs());
                count_scan_slice(&mut counts, scratch);
            }
            BlockPins::BlockLocal(shared_from_counts(counts))
        }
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
#[cfg(test)]
fn shared_block_nodes<'a>(ways: impl Iterator<Item = &'a [i64]>) -> FxHashSet<i64> {
    let mut counts: FxHashMap<i64, u8> = FxHashMap::default();
    for refs in ways {
        count_scan_slice(&mut counts, refs);
    }
    shared_from_counts(counts)
}

fn count_scan_slice(counts: &mut FxHashMap<i64, u8>, refs: &[i64]) {
    for &node_id in shared_scan_slice(refs) {
        counts
            .entry(node_id)
            .and_modify(|c| *c = c.saturating_add(1))
            .or_insert(1);
    }
}

fn shared_from_counts(counts: FxHashMap<i64, u8>) -> FxHashSet<i64> {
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
        BlockPins, MembersForBlock, PinSource, block_pins, fill_mask_from_pin_bitmap, member_bit,
        shared_block_nodes,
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

    fn members_of(block: &pbfhogg::PrimitiveBlock, members: &MembersForBlock<'_>) -> Vec<bool> {
        block
            .groups()
            .flat_map(|group| group.ways())
            .enumerate()
            .map(|(pos, way)| members.is_member(pos, way.id()))
            .collect()
    }

    #[test]
    fn bitmap_membership_is_positional() {
        let three = way_block_for_members(&[10, 11, 12]);
        assert_eq!(
            members_of(&three, &MembersForBlock::Bitmap(&[0x05])),
            [true, false, true]
        );
        let nine = way_block_for_members(&(1..=9).collect::<Vec<_>>());
        assert_eq!(
            members_of(&nine, &MembersForBlock::Bitmap(&[0, 1])),
            [false, false, false, false, false, false, false, false, true]
        );
    }

    #[test]
    fn bitmap_and_set_arms_agree() {
        let block = way_block_for_members(&[10, 11, 12]);
        let expected: rustc_hash::FxHashSet<i64> = [11].into_iter().collect();
        assert_eq!(
            members_of(&block, &MembersForBlock::Bitmap(&[0x02])),
            members_of(&block, &MembersForBlock::Set(&expected))
        );
    }

    #[test]
    fn block_pins_follow_the_pin_source() {
        let block = way_block_for_members(&[10, 11, 12]);
        let mut scratch = Vec::new();
        // Each fixture way has its own two refs: nothing is shared.
        let BlockPins::BlockLocal(shared) = block_pins(&block, PinSource::BlockLocal, &mut scratch)
        else {
            panic!("block-local pin source must build a block-local set");
        };
        assert!(shared.is_empty());
        assert!(matches!(
            block_pins(&block, PinSource::Injected, &mut scratch),
            BlockPins::Injected
        ));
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
