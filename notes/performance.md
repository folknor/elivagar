# Performance

Findings from the 2026-11-17 performance hunt: twelve codex hunters
(gpt-6.1-sol), one per stage of the tilegen hot path, each reading code only
(no documents, no history, nothing built or run). Every claim below is the
hunters' source reading, not a measurement; payoffs are hypotheses for a
benchmark to settle. The raw reports are in the commit preceding the one that
added this file. Where two hunters proposed different redesigns for one
bottleneck, the entry records both. Where several scopes reported the same
mechanism, that is noted as a fact about the reports. Defects the hunters
found on the way are in `notes/bugs.md`; the encode-side materialization
chain (tile model built from owned features, MVT commands as the
intermediate representation) is filed with the existing entry on that
mechanism in `notes/structural.md`. Several entries touch items the
standing backlog `notes/performance-backlog.md` parks; those are named
where they apply.

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

---

# Ingest: phase12, nodes, ways, relations

## PERF-007 - Locations-on-ways blocks are walked and decoded several times

Blocked on pbfhogg: the 0.7.0 hook carries no tags and lends each way for
the call only. Medium value. Reported by the phase12-actors,
node-way-resolution and line-kernels hunters.

Everything elivagar can do through pbfhogg 0.7.0's public API has landed:
one walk per way task, inline locations decoded once with extent folded in,
refs decoded only for ways past the untagged-skip, the per-way refs,
non-member E7 coordinates and pin mask held in task-scoped scratch, and
the way count and pin bitmap length check riding on block validation
(`WayCheck` through `to_primitiveblock_projecting`, using validation's ref
count, so `decode_blob` no longer walks or decodes refs). What remains:
under block-local pins the pin pre-pass decodes every way's refs and the
way task decodes them again for ways past the untagged skip. Sparred: wire
offsets alone would still leave two decodes, and `ValidatedWay` exposes
neither its packed spans nor a way to reopen them against the accepted
block; folding extent or eager E7 into the projection without tags would
decode every way's coordinates twice or retain extent-only coordinates.
Redesign, needing a pbfhogg API: a validated interface with tag access at
the point that owns the decode plus reusable decoded geometry spans, so
the consumer selects before materializing, reuses refs the pin pre-pass
already decoded, and folds extent from the same E7 decode. Relation
members must still retain E7 for the way index; emission still reads exact
E7 for closure and dateline lifting.

Refused: a streaming lift that projects source-open non-member ways
straight into Mercator without the E7 scratch. It would be a second
implementation of the seam-lift rule in `lift_way` that must agree with
it bit for bit, to save one pass over a buffer that is now reused.

Risks. Extent must stay comprehensive (unselected and untagged ways count,
because locations input can omit untagged nodes) and keep both ordinary and
shifted longitude extrema for the dateline decision (`phase12/extent.rs`).
Keep full malformed-array detection; missing location arrays keep today's
missing-reference outcome; block-local pins count across the same ways as
today, including ways later rejected by matching. Publish nothing from a block
that later fails validation.

## PERF-008 - Node blocks run on fixed pools while Rayon idles

Residue. The one-scheduler rewrite (decode, classify, process and publish
per block on shared workers) was weighed and refused; the reasoning is in
the `phase12` module doc. Fixed pools lend cores through the kernel when
another pool has runnable work, and denmark locations (064303a5) holds 31
to 31.6 of 32 cores through the whole read.

What remains is the node phase, where Rayon has nothing runnable until the
first way block. Locations node workers are `(T / 4).clamp(2, 6)`: on
planet locations (0d9cea4e, 23a86835, 32 threads) the node phase ran about
14 s at about 8 cores with `node_block_send` 13.8 s, six workers busy 83.6
worker-seconds. Raw node workers are `(T / 2).clamp(2, 12)`: raw denmark
(a1dc6b7d) ran its node phase about 0.3 s at 15 to 24 of 32 cores; its
`node_block_send` also covers ordered-apply credits, so a shared pool would
not help where segments wait on apply order. Node blocks as Rayon tasks
(locations order-free with per-task sinks merged at join; raw building
segments for the existing ordered assembler under its credit window) is
the candidate.

The relation prepass no longer gates the first way block on planet
locations (under pbfhogg 0.7.0 it reads only the relation frames), so the
node phase is on the critical path. Fresh baseline (35d5165e, 12ecf29, 32
threads): node phase about 10.5 s at about 12 of 32 cores, decoders parked,
`node_block_send` 9.9 s, `phase12_node_blocks_ns` 55.8 thread-s.

Widening the locations pool to the cores decode leaves (22) was sparred,
built and measured, and lost: one run each (a37cd651 against 35d5165e),
`node_block_send` fell to 2.8 s but `phase12_node_blocks_ns` rose to 83.8
thread-s for the same nodes, `phase12_spill_read_ns` 106.7 to 129.9 s,
`sort_chunk_write` 80 to 102 s, phase12 296.2 to 307.6 s, run 406.7 to
419.5 s. Reverted. The node span excludes a worker's own append and spill,
so the extra elapsed is processing slowed by what ran beside it; the
detached spill and chunk-writer path is the first suspect, ahead of the
coalescer's append lock. Before trying width, a shared Rayon pool or the
one-scheduler shape again: alternate six and 22 on one host, capture first
way dispatch and last node completion, and split append lock wait and copy
from detached sort and write, by producer and time. Process write bytes by
10 s rose 8.4 to 18.1 GB in the wide run, consistent with a faster node
prefix whose gain the main read then lost. On raw input the prize is
bounded by the idle cores of a short node phase.

## The main pass still walks each relation block once to count it

`routed_kind` now routes by `element_kinds`, so no block is walked to learn
its kind. The main pass still walks each relation block's relations once
before the tail walks them, to count them for `check_prepass_relations`:
pbfhogg 0.7.0 counts every element at block validation but keeps
`element_count` crate-private. Counting in the tail instead was sparred and
refused: on a spilled run the tail reads replayed frames, which would make
replay correctness a premise of the check, and a replay omission that
coincided with an index-skipped frame would pass it. The fix is upstream: a
public validated element count (filed in bz against pbfhogg); then read it
in `routed_kind`. Relation blocks are a small share of any extract.

---

# The sort seam

## PERF-012 - The partition merge itself, after the chunk directory landing

Narrowed. Reported by the sort and assemble-schedule hunters. The storage
half landed: every chunk file has one sectioned layout whose sections carry
a directory over the partition's fixed 4096-bucket grid (exact decoded
bytes, records and seek points per populated bucket), and compressed
sections are inline-headed frames closing at a bucket edge past 256 KiB.
Hot-partition planning reads directories only, with no record scan; a
compressed piece replays less than one frame instead of its section prefix;
the split trigger and piece sizes are both decoded bytes under every codec;
readers are bounded to their extent beneath the buffer; exhausted merge
sources drop reader and buffers at once; the writer patches its tables
without asking the `BufWriter` for its position. Piece readers validate
every directory entry they are routed by, and frame termination (the LZ4
EndMark included) is checked by whichever reader consumes a frame's last
record (`sort/format.rs` module doc). Measured at 3309e69 against
0922382, denmark locations tilegen bench, uncompressed chunks, best of 3:
assemble 1259 to 827 ms (-34%), run end 6.89 to 6.79 s (`fc15542d` parent,
`9e2b6a92` landing); phase12, which now also writes the directories, read
3465 to 3797 ms in this one pair and is unconfirmed as cost or noise.
`--raw-exact` tile blobs identical against the parent, unsplit and with
the split target forced to 10^6 (1482 order slots).

Refused from the original redesign: blocks cut at arbitrary record
boundaries with first/last tile bounds. Sources then share no seek points,
so a cut needs a mid-block stop by decoded key, which leaves no single
validation owner for a block's records; shared bucket edges are the cut
points instead. (The piece ceiling later rose to 128 when assemble
workers began encoding their own slots serially.)

Since: piece planning runs on the worker count of threads (planet 6.3 to
1.7 s before workers start), cuts snap to the nearest edge with records on
both sides (no unsplit 1%/99% partitions, no record-empty pieces), and two
instruments split the reader time. The merge-loop list (loser tree, cached
comparison prefixes, winner-run draining, direct single-source path) was
refused on planet numbers; reasoning at `PartitionMergeReader`, numbers in
reference/performance.md "Where planet assemble waits".

Residue: planet assemble waits in synchronous reads (954 of 1320 summed
reader-seconds in `66df9ebe`; claim waits 0.026 s). Unknown is whether the
slots that govern completion are held by request latency, aggregate device
bandwidth (the merge pulls about 2.8 GB/s alongside output writes), or
their own serial work; the writer's batch wait cannot say which. Whole-extent
`POSIX_FADV_WILLNEED` was inconclusive in two single runs (`598a69f1`,
`7b3437a7`). Shared chunk handles landed (one descriptor per chunk,
positional reads, codec owned by the chunk): planet assemble 115.2 to
108.2 s in one clean-against-dirty pair (`8273bfb9`, `119e158f`), inside
the earlier spread, so not a settled speedup; `sort_merge_read_wait_ns`
no longer includes opens, so it does not compare across that change.
Candidates: a bounded lookahead at fixed worker count, prioritising the
slots the writer waits on, for latency (oversubscribing workers was
weighed and rejected as a discriminator: it also changes CPU contention,
claim run-ahead and park overshoot); compressed chunks for bandwidth, at
their phase12 and decode cost. No host
tilegen block sets `compress_sort_chunks`, so the compressed path has no
bench cell. Germany cells are cache-state dominated (`cdce2757` 11.3 s
against `fd752341` 8.1 s assemble, same binary, reader total 109.5 s
against 50.4 s), so judge read designs on planet or a cache-controlled cell.
z14 buckets hold four Hilbert ids, so four expensive z14 tiles in one
bucket are indivisible; one-tile buckets would need a directory format
change.

Spill-side ideas filed with this entry and unpriced: 16-byte arena
descriptors (page-local u32 offset and length together), which would fit
more records under the spill budget and so change spill count and fan-in,
against a prior page-ownership experiment that grew memory and slowed
spills (`sort/write.rs`); radix sort for large spill batches.
