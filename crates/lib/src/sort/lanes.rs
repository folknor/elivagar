//! Spill lanes: the parallel inside of one spill.
//!
//! A spill stays synchronous to the producer whose append trips the budget,
//! but its sort and plain write run on that producer plus helper OS threads
//! borrowed for the spill alone. Helpers are scoped threads, never Rayon:
//! producers run inside Rayon (way tasks, the relation fold, ocean jobs
//! that hold their worker's checked-out scratch across the whole job) or
//! on fixed node workers, and a Rayon join inside the spill
//! would let the waiting producer execute another producer's job mid-spill.
//! Blocked in a scope join, the producer executes nothing else, exactly as
//! when it wrote alone, and the helpers need nothing but the arena and the
//! file to finish.
//!
//! The helper count is a per-coalescer budget claimed without waiting
//! ([`HelperSlots`]); a spill that finds no free slot runs on its producer
//! alone, so no spill ever queues behind another.
//!
//! Weighed and refused (2026-12-01): a dedicated spill writer thread that
//! takes detached buffers off producers. On denmark locations every phase12
//! spill trips at the end of the read, when 31 of 32 cores are already idle,
//! so a writer could overlap only the 0.1 s relation tail while the residual
//! at `finish` stays serial; on a CPU-saturated planet read it moves the same
//! write CPU to another thread and keeps up to its cap of detached GiB
//! buffers resident. The cost was the serial sort and write themselves.
//!
//! Also weighed and refused (2026-12-02): withholding helpers while the main
//! read runs, on the theory that mid-read spills steal cores from a saturated
//! read. On planet locations (bygg, 32 threads) 269 of 299 spills start
//! during the read; running them on their producers alone saved about 690
//! core-seconds but lengthened phase12 from 315 to 342 s and raised peak anon
//! memory by 2 GB (one run per arm, reference/performance.md "Spill lanes
//! during the planet read"). A producer that trips a spill also holds its way
//! admission ticket through it, so a shorter spill frees admission sooner.
//! `ELIVAGAR_PHASE12_READ_SPILL_LANES` repeats the experiment.

use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// Fewest records a lane is worth spawning for; smaller spills (tests,
/// ocean tails) keep the single-lane path.
pub(super) const MIN_RECORDS_PER_LANE: usize = 1 << 16;

/// Keys sampled per lane when choosing splitters.
const SAMPLES_PER_LANE: usize = 64;

/// Free helper threads one coalescer may lend to its spills.
pub(super) struct HelperSlots(AtomicUsize);

impl HelperSlots {
    pub(super) fn new(helpers: usize) -> Self {
        Self(AtomicUsize::new(helpers))
    }

    /// Claim up to `want` helpers without waiting. The claim returns its
    /// slots on drop, after the spill's thread scope has joined them all.
    pub(super) fn claim(&self, want: usize) -> HelperClaim<'_> {
        let mut free = self.0.load(Ordering::Relaxed);
        loop {
            let take = want.min(free);
            if take == 0 {
                return HelperClaim {
                    slots: self,
                    count: 0,
                };
            }
            match self.0.compare_exchange_weak(
                free,
                free - take,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return HelperClaim {
                        slots: self,
                        count: take,
                    };
                }
                Err(now) => free = now,
            }
        }
    }
}

pub(super) struct HelperClaim<'a> {
    slots: &'a HelperSlots,
    count: usize,
}

impl HelperClaim<'_> {
    pub(super) fn count(&self) -> usize {
        self.count
    }
}

impl Drop for HelperClaim<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            self.slots.0.fetch_add(self.count, Ordering::AcqRel);
        }
    }
}

/// Lanes a spill of `records` records would use with no helper limit.
pub(super) fn lane_target(records: usize, max_lanes: usize) -> usize {
    (records / MIN_RECORDS_PER_LANE).clamp(1, max_lanes.max(1))
}

/// Run `work(lane)` for every lane, lane 0 on the caller, the rest on scoped
/// helper threads, and return the results in lane order. A helper that
/// cannot be spawned has its lane run on the caller instead; a helper panic
/// propagates once every started helper has joined.
pub(super) fn run_lanes<T: Send>(lanes: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    run_lanes_with(lanes, |_| true, work)
}

/// [`run_lanes`] with a spawn gate, so tests can refuse helpers.
pub(super) fn run_lanes_with<T: Send>(
    lanes: usize,
    may_spawn: impl Fn(usize) -> bool,
    work: impl Fn(usize) -> T + Sync,
) -> Vec<T> {
    let work = &work;
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(lanes.saturating_sub(1));
        let mut inline = Vec::new();
        for lane in 1..lanes {
            let spawned = if may_spawn(lane) {
                std::thread::Builder::new()
                    .name("elivagar-spill".into())
                    .spawn_scoped(scope, move || work(lane))
                    .ok()
            } else {
                None
            };
            match spawned {
                Some(handle) => handles.push((lane, handle)),
                None => inline.push(lane),
            }
        }
        let mut out: Vec<Option<T>> = (0..lanes.max(1)).map(|_| None).collect();
        out[0] = Some(work(0));
        for lane in inline {
            out[lane] = Some(work(lane));
        }
        let mut panic = None;
        for (lane, handle) in handles {
            match handle.join() {
                Ok(value) => out[lane] = Some(value),
                Err(payload) => panic = panic.or(Some(payload)),
            }
        }
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
        out.into_iter().flatten().collect()
    })
}

/// `sort_payload_records_total` on `lanes` lanes: a sample sort. Splitter
/// keys cut the key space into one range per lane; each lane counts its
/// contiguous input shard per range, prefix sums give every (shard, range)
/// pair an exclusive interval, each shard scatters into its intervals, and
/// each range is then sorted alone. Equal keys always share a range, so the
/// per-range sort is the full total order and the result is the slice the
/// serial sort would produce. Costs one more descriptor vector while the
/// scatter runs; the input vector is dropped before the ranges sort.
pub(super) fn sort_payload_records_lanes<O: RecordOrder>(
    records: Vec<PayloadRef>,
    payload: &[u8],
    lanes: usize,
) -> Vec<PayloadRef> {
    let n = records.len();
    if lanes <= 1 || n < 2 {
        let mut records = records;
        sort_payload_records_total::<O>(&mut records, payload);
        return records;
    }
    let splitters = splitters(&records, lanes);
    let range_of = |key: SortKey| splitters.partition_point(|&s| s <= key.raw());
    let shard_len = n.div_ceil(lanes);
    let shard = |lane: usize| {
        let start = (lane * shard_len).min(n);
        &records[start..(start + shard_len).min(n)]
    };

    let counts: Vec<Vec<usize>> = run_lanes(lanes, |lane| {
        let mut count = vec![0usize; lanes];
        for r in shard(lane) {
            count[range_of(r.key)] += 1;
        }
        count
    });

    let mut sorted: Vec<PayloadRef> = Vec::with_capacity(n);
    let mut range_lens = vec![0usize; lanes];
    for count in &counts {
        for (len, c) in range_lens.iter_mut().zip(count) {
            *len += c;
        }
    }
    // Carve the destination into ranges, then each range into one interval
    // per shard, so every shard owns a disjoint set of slices.
    let mut rows: Vec<Vec<&mut [MaybeUninit<PayloadRef>]>> =
        (0..lanes).map(|_| Vec::with_capacity(lanes)).collect();
    let mut rest = &mut sorted.spare_capacity_mut()[..n];
    for range in 0..lanes {
        let (mut range_slots, tail) = rest.split_at_mut(range_lens[range]);
        rest = tail;
        for (row, count) in rows.iter_mut().zip(&counts) {
            let (interval, tail) = range_slots.split_at_mut(count[range]);
            range_slots = tail;
            row.push(interval);
        }
    }
    let rows: Vec<std::sync::Mutex<Vec<&mut [MaybeUninit<PayloadRef>]>>> =
        rows.into_iter().map(std::sync::Mutex::new).collect();
    let filled = run_lanes(lanes, |lane| {
        let mut row = rows[lane]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cursor = vec![0usize; lanes];
        for &r in shard(lane) {
            let range = range_of(r.key);
            row[range][cursor[range]].write(r);
            cursor[range] += 1;
        }
        row.iter()
            .zip(&cursor)
            .all(|(slots, &at)| slots.len() == at)
    });
    drop(rows);
    assert!(
        filled.iter().all(|&full| full),
        "spill scatter left a destination slot unwritten"
    );
    // SAFETY: the intervals partition `sorted[..n]` exactly (their lengths
    // are the per-shard counts, summed per range), and every lane wrote each
    // slot of its intervals, which the assertion above checked.
    unsafe { sorted.set_len(n) };
    drop(records);

    let mut ranges: Vec<std::sync::Mutex<&mut [PayloadRef]>> = Vec::with_capacity(lanes);
    let mut rest = sorted.as_mut_slice();
    for &len in &range_lens {
        let (range, tail) = rest.split_at_mut(len);
        rest = tail;
        ranges.push(std::sync::Mutex::new(range));
    }
    run_lanes(lanes, |lane| {
        let mut range = ranges[lane]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sort_payload_records_total::<O>(&mut range, payload);
    });
    drop(ranges);
    sorted
}

/// `lanes - 1` ascending splitter keys from an evenly strided key sample.
/// Repeats are allowed and leave ranges empty.
fn splitters(records: &[PayloadRef], lanes: usize) -> Vec<u64> {
    let samples = (lanes * SAMPLES_PER_LANE).min(records.len());
    let stride = records.len() / samples;
    let mut sample: Vec<u64> = (0..samples)
        .map(|i| records[i * stride].key.raw())
        .collect();
    sample.sort_unstable();
    (1..lanes)
        .map(|lane| sample[lane * samples / lanes])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shortbread::Layer;
    use crate::tiling::TileId;

    #[allow(clippy::cast_possible_truncation)]
    fn arena(n: usize, distinct_keys: u64) -> (Vec<PayloadRef>, Vec<u8>) {
        let mut payload = Vec::new();
        let mut records = Vec::with_capacity(n);
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..n {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let tile = TileId::at(
                14,
                (state % 64) as u32,
                ((state >> 8) % distinct_keys.max(1)) as u32,
            );
            let key = SortKey::new(tile, Layer::Ocean, 0);
            let offset = payload.len();
            let bytes = (state >> 20).to_le_bytes();
            let len = 8 + i % 5;
            payload.extend_from_slice(&bytes);
            payload.extend(std::iter::repeat_n((i % 251) as u8, len - 8));
            records.push(PayloadRef { key, offset, len });
        }
        (records, payload)
    }

    fn serial(records: &[PayloadRef], payload: &[u8]) -> Vec<PayloadRef> {
        let mut records = records.to_vec();
        sort_payload_records_total::<FeatureOrder>(&mut records, payload);
        records
    }

    fn same_order(a: &[PayloadRef], b: &[PayloadRef], payload: &[u8]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(x, y)| x.key == y.key && x.bytes(payload) == y.bytes(payload))
    }

    #[test]
    fn lane_sort_matches_the_serial_total_order() {
        for (n, keys, lanes) in [(10_000, 4096, 7), (10_000, 3, 8), (5, 2, 8), (1000, 1, 4)] {
            let (records, payload) = arena(n, keys);
            let expected = serial(&records, &payload);
            let got = sort_payload_records_lanes::<FeatureOrder>(records, &payload, lanes);
            assert!(
                same_order(&got, &expected, &payload),
                "n {n} keys {keys} lanes {lanes}"
            );
        }
    }

    #[test]
    fn refused_helpers_run_their_lanes_on_the_caller() {
        let out = run_lanes_with(5, |lane| lane % 2 == 0, |lane| lane * 10);
        assert_eq!(out, vec![0, 10, 20, 30, 40]);
    }

    #[test]
    fn helper_claims_never_exceed_the_budget_and_return_on_drop() {
        let slots = HelperSlots::new(3);
        let a = slots.claim(2);
        let b = slots.claim(5);
        assert_eq!((a.count(), b.count()), (2, 1));
        assert_eq!(slots.claim(1).count(), 0);
        drop(a);
        assert_eq!(slots.claim(9).count(), 2);
    }
}
