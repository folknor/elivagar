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

Blocked on pbfhogg (pbfhogg ticket 88, no release exposes the machinery).
Medium value. Reported by the phase12-actors, node-way-resolution and
line-kernels hunters.

Everything elivagar can do through pbfhogg 0.6.0's public API has landed:
one walk per way task, inline locations decoded once with extent folded in,
refs decoded only for ways past the untagged-skip, and the per-way refs,
non-member E7 coordinates and pin mask held in task-scoped scratch. What
remains is the duplicate scan across the boundary: block construction
already counts every way's ref and location arrays, and `decode_blob`'s
`scan_ways` counts refs again for the pin bitmap length check. Redesign: an
elivagar-shaped validated block result built on pbfhogg's
`BlockBuffer::project`, `GroupProjection` and a `WaySpans`-like hook
(crate-private in 0.6.0; pbfhogg c8a162bb proved the hook shape
internally), carrying validated counts, endpoint ids and coordinate spans,
and projecting selected geometry straight into its consumer. Relation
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

It pays nothing on planet locations while the relation prepass gates the
first way block: there the node phase finished about 24 s before
`prepass_join` released the router (see the prepass entry below), so a
faster node phase only waits longer, and shares disk with the prepass
while it runs. Take it after that entry; on raw input the prize is bounded
by the idle cores of a short node phase.

## The relation prepass is unmeasured, and on injected input reads every relation blob for boundary metadata alone

Filed by the spar accountant from the relation-plan scout's report.
Under injected membership (every standing and bench dataset, the
`-locations-prepass` files) the prepass in `phase12/prepass.rs` still runs a
full relations-only read through `BlobFilter::only_relations()`, decoding
every relation blob only to fold boundary-way metadata; the main pass then
decodes the same blobs again. Its duration goes to stderr only
("Relation prepass: N.Ns"); no sidecar counter records it. On extracts
`prepass_join_wait_ns` is near zero because the prepass overlaps the node
phase (denmark locations 064303a5: 0.0015 ms), but on planet it gates the
way phase: planet locations (0d9cea4e, 23a86835, bygg) logged
`prepass_join` 30.6 s. Its samples show the node phase ending near 14 s,
then about 24 s at under half a core of user time while physical reads
climb from 33 to 100 GB at about 2.75 GB/s, ways starting near 38 s.
That is the prepass reading the whole file for boundary metadata while
the router waits at the first way block. The cell predates e2ba7af and
ba65b91, so re-measure at HEAD. Now that raw node blocks run on a pool,
the capacity it overlapped on extracts is no longer idle either (the
module doc says the contention was never measured). First step: a `*_ns`
busy counter for the prepass, then a profile deciding whether boundary
metadata should come from the main pass or a projection.

## `routed_kind` walks every relation block because elivagar is pinned to pbfhogg 0.6.0

Filed by the spar accountant from the relation-plan scout's report.
pbfhogg shipped `PrimitiveBlock::element_kinds` (its commit 261a3749,
pbfhogg#66, closed 2026-11-15) so a consumer can learn a block's element
kinds without walking it; the ticket notes relation blocks are walked
twice. elivagar still resolves pbfhogg 0.6.0 (`Cargo.lock`), which predates
it, so `routed_kind` in `phase12/input.rs` walks each relation and
Mixed-labelled block before the tail walks it again. The fix is here: move
to a pbfhogg release carrying `element_kinds` and replace the walk, after
checking the release for other behaviour changes the pipeline relies on.

## PERF-009 - Planet spills on helper lanes are unmeasured

Spills now sort and write on their producer plus free helper lanes
(`sort/lanes.rs`, reference/performance.md "Spill lanes"); the dedicated
writer thread is refused there. Denmark gained 0.75 s of phase12 because
its spills all land after the read. Planet's 290 spills (116 s of summed
`sort_chunk_write`, cell 0d9cea4e) mostly land mid-read on saturated
cores, where lanes add the scatter pass and compete with the read, and a
way task still holds its admission ticket through a spill it trips. A
planet locations run with lanes exists (`fea81ac9`, f117beb: wall 449 s,
phase12 330 s, 299 spills, `sort_chunk_write` 116.8 s summed; see
reference/performance.md "The sort seam at planet, and why it stays"), but
it has no single-lane arm, so it prices neither. A lanes-off planet run at
the same commit does; if mid-read lanes cost more than
they save, the fix is a lane cap that depends on whether the read is still
running, not a writer thread.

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
`7b3437a7`). Candidates once that is split: a bounded next-extent prefetch
or asynchronous reads for latency; shared file handles per chunk to drop the
per-slot open, magic check and seek (127293 slots, fan-in up to 299);
compressed chunks for bandwidth, at their phase12 and decode cost. No host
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

---

# The polygon engine

## PERF-048 - Rectangle fallbacks rebuild subject segments for each cut

Measured 2026-12-02 with temporary timers (hotpath `f05282ad`, denmark raw,
default block, bygg): `intersect_rect_into` 6,340 calls, 2.20 thread-s,
346 us each, half of all rect-clip time; 6,298 of those calls are pyramid
wrapper fallbacks (`intersect_shapes_with_rect` refusals, 6,185 OSM and 113
ocean), the rest direct callers. Each call clears the overlay and rebuilds
the subject's segments. Unknown, and to be measured before any design: how
often one parent shape is refused by several children (repeat uploads of
one subject), weighted by subject vertices, and how the 346 us splits
between upload, overlay and output cleanup. A reuse design must keep each
cut's input segment order (the engine's tie rule depends on it) and give
each rect its own mutable working state; sharing noding across cuts needs
its own correctness argument.

## PERF-049 - World ocean-build under hotpath is killed in assemble on bygg

`brokkr bench --hotpath --iterations 1 ocean-build` (`4eaaa908`, 2026-12-02,
bygg, 29 GB available) finished the ocean phase in 46.4 s and was killed by
signal 9 after ASSEMBLE_START, so no hotpath report was written. Cause not
confirmed (no kernel or cgroup evidence read); earlier failed ocean-build
cells `255fef9d` and `4fd11af1` were not examined. Until it runs, the world
artifact build has no per-function profile, and descent and rect-clip cost
on it is unpriced.

## PERF-050 - Pyramid scratch pools keep every capacity they ever held

Memory policy, partly measured. Found while moving ocean passes onto a job
tree.

`PyramidScratch` batch pools and the overlay `ContourPool` recycle every
buffer they are given and never shrink (`pyramid.rs` `return_batch`,
`polygon.rs` `recycle_contour`). `take_vec_with_capacity` hands out any
pooled buffer at least as large as asked for (and scans the whole pool
twice when none fits), so a small fragment cut on a scratch that once held
a million-vertex piece can carry that capacity to another worker. Ocean
workers park their scratch in a thread-local for the whole process. The job
tree runs range jobs and cells over the handoff size on a scratch of their
own to limit this, and world ocean-build peak RSS fell from 18.3 to 13.0 GB
with it, but nothing bounds what a parked pool retains.

Measured 2026-12-02 at 3ba1db7 with a temporary probe summing `Vec`
capacities over every live overlay engine, sampled at extraction exits
(active and parked engines not separated; scan trees and the simplifier not
counted): on a world ocean-build the highest reported high-pass snapshot
held 1.84 GB in the contour pools against about 0.5 GB in all engine-owned
arrays together (split 0.21, graph 0.17, segments 0.10, extraction 0.03),
and the pool term rose across every reported snapshot. On computed denmark
the OSM phase never exceeded 32 MB for all engines. Pool contents come from
many routes (extraction copies, root copies, identity and fast clips, cell
rescaling), and the sample cannot say which grew them.

First experiment: a retained-byte cap at ocean park-back, judged on bytes
at park-back plus same-run RSS and wall. If it loses on timing, attribute
capacity growth and reuse by route before considering size classes or an
arena that replaces extraction's contour copies.

## PERF-028 - Way polygons re-quantize and re-normalize per layer match

Unpriced sharing question. Reported by the pyramid hunter.

`emit_polygon_feature` (`emit.rs`) quantizes a closed way's coordinates for
every polygon layer match, and `emit_shape_pyramid` normalizes the root
again for each one. Relation components already go through one prepared
`BasePolygon` borrowed by every match, via `emit_normalized_pyramid`, but
that path still copies the polygon into its working batch, and shifted
world copies are rebuilt per match. Proposal: quantize and normalize a way
polygon once and borrow it across its matches, and share emitted geometry
only where the full policy (root zoom, caps, area, tolerance) matches.
Price it first: count ways with more than one polygon match, and time
quantization plus root normalization per extra match against phase12 read
CPU, as was done for line sharing.

---

# Ocean

The three entries below come from one timing of the artifact-active denmark
band (edc1233, bygg, 2026-12-02): production cell `585c15ab`, ocean phase
861 ms of 2.7 s wall, then temporary per-stage timers in `process_pass`
(cell `73c31b20`, dirty, timers removed). Low pass: open and hash 1 ms,
parse 5 ms, union 56 ms, job tree 374 ms. High pass: hash 33 ms, parse
167 ms, job tree 213 ms.

## The high-pass extract clip runs protruding records through the general boolean

Unmeasured beyond the stage timer. Found while pricing the artifact
auxiliary representation (refused, reasoning at `pass_owns_root_range`).

In `push_quantized_pieces` (`ocean/emit.rs`), a polygon from an accepted
record whose quantized bbox protrudes beyond the extract's data rect is
clipped whole by `intersect_rect_into`, the general overlay: every subject
ring becomes segments, sorted, noded and extracted, against a rectangle.
On denmark the high-pass parse stage is 167 ms wall, of which summed clip
CPU is 712 ms and quantize 14 ms; 38 records accepted, largest resulting
piece 507,266 vertices. The stage bounds the wall saving at 167 ms and no
per-record timing exists. Any route other than the current overlay (the
descent's rect clip, a pre-cut source) changes output, since the pyramid's
root choice depends on each piece's clipped extent; first step is a
per-record timer to see whether one record is the stage's tail.

## The low-pass job tree spends 374 ms emitting 124 band features

Unattributed. Same timing as above.

On denmark the low pass's job tree runs 374 ms wall to emit 124 features
from 444 unioned shapes; the largest shape has 153,759 vertices and is the
leading suspect for the tail, but the timer covers root normalization,
clipping, simplification, emission and spill together. First step: count
jobs per piece and time the largest piece's root preparation.

## Low and high ocean passes run one after the other

Unmeasured. Same timing as above.

`pipeline/mod.rs` runs the two passes serially. Their geometry is
independent, their emitted zooms are disjoint (so their sort keys never
tie), and both end in a tail with idle workers (374 ms and 213 ms job trees
above). Running them concurrently with a shared spill and bounded scratch
would let the tails overlap without changing any tile; it costs holding
both passes' pieces at once, which is small for an extract and must be
priced for world ocean-build.

## PERF-031 - Ocean records go through the generic sort

Rewrite; strongest for artifact-absent runs and `ocean-build`. Reported by
the ocean hunter; overlaps backlog item 19.

Full fills dominate the artifact-absent ocean volume. `emit_full_subtree`
(`geometry/poly/pyramid.rs`) expands a full buffered cell into one
full-tile record per owned descendant (1 + 4 + ... + 4^d). The
`full_fill_{osm,ocean}_{subtrees,tiles}` counters (tiles = owned sink visits,
before `ocean_sink`'s first-emitted zoom filter) measured on plantasjen at
`1e05b8a`-dirty, 2026-11-29: world `ocean-build` `592067d1` 200,750,758
full-fill tiles from 9,728,966 subtrees of about 223M ocean records, OCEAN
56.6 s, ASSEMBLE 179.8 s, wall 3m57s; denmark `computed` block `9044f94f`
1,122,602 of 1,420,522 ocean records, ocean phase 8.5 s; denmark default
(artifact-active) `b37f7f4b` 0 ocean full fills and 2,407 OSM full-fill tiles
from 2,259 subtrees out of 15,963,073 sort records. OSM full fills are
negligible, so symbolic fills are an ocean-producer concern, not a shared
pyramid/sort/assembly rewrite. Order is easy: `FeatureOrder` puts feature id
first and `FULL_FILL_FEATURE_ID` is `u64::MAX`, so k fill copies follow the
fragments of a tile. Hard parts: ownership and first-emitted zoom must match,
overlap multiplicity, and `add_run` placement versus repeated `add_tile_id`
past the dedup cap (storage layout, not decoded bytes). Payoff is the
artifact rebuild per policy bump or shapefile refresh, and runs that compute
ocean deliberately (dm6's default block, any MLT block - PERF-047).

Beyond the full-fill expansion, each ocean polygon becomes a
generic sort payload via `ocean_sink`. Each pass collects every parsed
piece before its job tree runs, keeping all source geometry alive for the
pass (`ocean/emit.rs`). Replace with
a producer owned by output partition: the partition gets its prepared source
geometry, partial cells produce deterministic ocean features or encoded layer
fields, full subtrees produce spans referencing a canonical full-water layer,
assembly combines them with its PBF tile stream, ocean-only spans go to
`add_run` and mixed tiles append the ocean layer before their single
compression. A bounded producer assigns deterministic piece identities through
an ordered coordinator without retaining all geometry. Writing a temporary
ocean archive and rereading it keeps the seam. Requests to siblings: the
pyramid yields full subtrees symbolically (it already takes owned fragments
and hands out jobs as it cuts, with ownership checked before clipping);
assembly gets a
partition-local ocean provider returning sparse layer data and runs.
Correctness: gather all contributions per tile, keep separate ocean features
(assembly keeps ocean features as separate singletons) and full-fill
multiplicity, follow the logical record order. When both grids use the same full shapefile, decode
once and build both grids from original coordinates (deriving z7 from z14
coordinates double-rounds).

## PERF-032 - Ocean shapefiles are hashed two or three times per run

Focused ownership change. Reported by the ocean hunter.

`resolve_ocean` hashes the named shapefile pairs at entry (`key.rs`), then each
checked pass reopens its source and hashes the whole mapping again
(`emit.rs`): distinct full and simplified sources twice each, a full-only
setup three times, more if roles alias one file. Open each distinct file pair
once, hash once, compare, and have consumers read that generation (pbfhogg's
`PinnedInput` and `ElementReader::open_with` show the model); provenance keeps
roles distinct. Hash with bounded buffers: `Shapefile::hashes` touches the
whole `.shp` mapping, which stays resident while parsed geometry accumulates.
An arbitrary mutable file cannot be validated without reading it; skipping the
last scan needs sources published as trusted immutable generations bound to
their XXH128 identity, and a metadata cache is not equivalent validation. This
cost sits outside `ocean_ms` (admission precedes the ocean section), so phase
timings omit it. Local step: `read_ring_points`
(`shapefile.rs`) allocates a fresh 64 KiB buffer per ring; read records or
bounded windows instead (backlog item 8).

## The end of the world ocean phase once ran near idle while writes climbed

Unattributed, one cell. Found by a scout reading process-wide sidecar
samples.

World `ocean-build` `592067d1` (plantasjen, 1e05b8a9c-dirty, wall 237 s,
ocean phase 0.008 to 56.565 s) ran at 0.08 to 0.25 cores from about 47.5 s
to 56.5 s of the ocean phase while the process's written bytes rose from
11.5 to 15.6 GB. That is about 9 s of a 56 s phase spent waiting on
something, most likely spill writes or their flush, but the samples are
process-wide and no counter attributes it. The cell predates the ocean
job tree (3ba1db7), which moved the phase to 21.1 s on bygg; whether the
tail survives there was not checked. First step: read the sidecar samples
of a current world ocean-build for the same pattern at the phase end, and
if present, time the ocean spill flush and sink writes with temporary
timers.

---

# Small local changes

## PERF-044 - Relations with over 16 tags allocate a tag vector

Local, unmeasured. The way path now reuses a block-scoped scratch like the
node worker. `relation_tags` (`pipeline/relations.rs`) collects into a
`SmallVec` with 16 inline slots, so only relations with more tags allocate,
once in the prepass and again in `relation_job`. How often that happens
is unmeasured; thread a reused buffer through only if a profile shows it.
