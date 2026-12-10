# Performance: baselines, gates, and how to read them

The durable measurement record for elivagar performance work. Specs written
against `reference/technical-implementation-spec.md` cite THIS document plus
brokkr's bench store (read with `brokkr results`, which also reads the
typed-command history in `.brokkr/results.db`) as the measurement record: the
pre-change baseline (host +
commit hash) a keep/revert verdict is read against comes from here, and after a
landing the post-change numbers are recorded here the same way.

## Discipline

- Every published number carries **host name** and **git commit hash** of the
  measured code. A number without both is not a baseline.
- Workflow: commit first, THEN benchmark, THEN write the hash-anchored numbers.
  Never benchmark uncommitted code (`brokkr bench` stores a run of a dirty
  tree but marks it dirty and never compares it; `.md` changes do not count
  as dirty).
- README.md performance numbers always come from plantasjen (the reference
  host).
- Bench runs (`brokkr bench`, registered in `brokkr.d/benches.toml`) live in
  brokkr's bench store or results server, not in git. Each stores its bound
  params, every child's argv and its measurement; query with `brokkr
  results`. Rows of the superseded typed commands stay in
  `.brokkr/results.db` (SQLite, tracked in git) with their literal
  subprocess invocation, found with `brokkr results --grep`.

## Hosts

**plantasjen** (reference host)
- AMD Ryzen 9 5900X, 12 cores / 24 threads, 4.95 GHz boost
- 30 GB DDR4, data on SSD (Samsung 990 PRO), source on NVMe

**dm6**
- AMD Ryzen 5 5600G, 6 cores / 12 threads, 4.46 GHz boost
- 32 GB DDR4, everything on NVMe
- Denmark: ~45s total (26s pbf, 8s ocean, 0.7s sort, 5s assemble)

**bygg**
- Source, data, scratch and target share one WD_BLACK SN850X 4 TB NVMe
  (`brokkr.d/hosts/bygg.toml`).
- The 2026-12-01 Denmark and planet cells (`064303a5`, `fea81ac9`)
  record a 32-thread pipeline budget (`res_threads`). For the memory
  available at measurement time, see the cell's `brokkr results` entry.

## Baselines (plantasjen, clean bench mode)

| dataset | commit | run | wall | phase12 | ocean | sort | assemble | reader | peak RSS | output |
|---|---|---|---|---|---|---|---|---|---|---|
| denmark | `a0fca65` | plain | 26.4s | 15.8s | 5.9s | 0.02s | 4.1s | - | 2.9 GB | 365 MB, 1.33M tiles / 170K unique |
| norway | `b26b335` | plain | 105.0s | 70.5s | 7.8s | - | 26.5s | - | 5.9 GB | 1.38 GB, 16.3M tiles / 804K unique |
| norway | `661cd1c` | `8d1d19ca` | 160.1s | 121.3s | 14.9s | 0.03s | 23.4s | 23.0s | 5.9 GB | 1.28 GB, 16.3M tiles / 820K unique |
| germany | `c3c1520` | `28e2b5b4` | 180.6s | 142.8s | 5.1s | 0.01s | 31.9s | 30.5s | 11.1 GB | 3.0 GB, 2.69M tiles / 347K unique |

Current HEAD readings, both artifact-active, locations variant, plantasjen
(2026-07-14, `b833fc8`). Per-phase RSS, core counts and `mi_commit` are
sidecar values transcribed here because the results row keeps only
`elapsed_ms`:

| dataset | run | wall | phase12 | ocean | assemble | peak RSS | mi_commit at phase12 end | phase12 majflt |
|---|---|---|---|---|---|---|---|---|
| north-america | `b9d6c12c` | 311.2s | 206.3s / 23.3 GB / 15.4 cores | 0.3s | 91.5s / 4.7 GB / 14.9 cores | 23.3 GB | **44.4 GB** | 1,933,730 |
| germany | `2d715357` | 61.3s | 36.7s / 6.58 GB / 16.6 cores | 2.0s | 16.7s / 3.2 GB / 12.3 cores | 6.9 GB | **16.2 GB** | 1,133 |

**These rows record the 2026-07-14 regression, RESOLVED 2026-07-15.** The
regressed quantity was live scratch retention, with `mi_commit` as its
loudest symptom: the i_overlay port moved the boolean engine's per-op
allocations into caller-owned scratch, and phase12's phase-lifetime
accumulators (the way-acc pool: 24 accs x ~770 MB at NA; the relation
tail's per-worker fold accumulators and their reduce-queue copies)
ratcheted that scratch capacity to ~20 GB of anon, evicting the page
cache and turning the tail's way_index mmap reads into the 1.93M major
faults. Bisect (NA phase12 peak anon): `e34cc7b` 5.4 GB good, `d20ddd5`
5.1 GB good, `659a187` OOM at 24.8 GB, `e2284ec` 21.0 GB - the port
introduced it, the de-churn fixed only germany's manifestation. The
three-way allocator A/B at HEAD, run before the bisect, refuted the
retention-in-mimalloc theory (sys-alloc: same 21.3 GB phase12 RSS, 3.8M
majflt, wall 413s vs 314s) and produced a germany data point for the
rip-out decision (sys-alloc and jemalloc both ~60s wall vs mimalloc 68s,
phase12 34-35s vs 42.7s).

The fix: way accs die with their block task, the relation tail drops its
geometry-scaled scratches per relation and finalizes fold accumulators
before they queue for reduce. Post-fix dirty-run readings (stored bench
rows follow the commit): NA wall 288s, phase12 170.3s / 5.64 GB peak
anon / 11.9K majflt, mi_commit_phase12_end 18.7 GB (from 44.6); germany
wall 63.5s, phase12 39.1s / 4.2 GB anon; denmark 10.0s. Output
byte-identical vs a clean-HEAD worktree build (regress
--file/--against: 1,296,999 tiles, raw-equal on every blob pair; the
blessed `ec5bd11` baseline predates the provenance block and cannot be
gated against - re-bless pending user decision). Germany
`mi_commit_phase12_end` stays at 14.2 GB against 4.2 GB anon: mimalloc
arena commitment under churn, owned by the rip-out decision in
`notes/planet-30gb-roadmap.md` (H6 allocator addendum).

The 12.4s (NA) / 5.15s (germany) serial gap between PHASE12_END and
OCEAN_START is explained: `b833fc8`'s provenance contract hashes the
input PBF single-threaded at run end (a full re-read). Real wall, ~5-8%
of a run - reporting, not pipeline. CLOSED 2026-07-15 (commit follows
this note): the hash runs on a background thread spawned before phase12
starts and joined at the checkpoint save, streamed through a fixed 8 MiB
buffer instead of a whole-file mmap so file-backed pages never inflate
the sampled RSS. The join carries `input_hash_join_wait_ns`; a non-zero
reading means the overlap assumption broke. Germany dirty-run readings
at the fix: gap 5.15s -> 0.30s, join wait 13us, phase12 31.2s against
the 32.2s stored baseline (the concurrent hash reader costs nothing
measurable), wall 47.9s dirty vs 59s stored - cache-warmth flattered,
the stored rows below are the honest number. Resumes still hash up
front by design: the checkpoint must be validated before any work runs
under it.

The post-fix allocator A/B at `98824b4` (stored bench-1 arms, plantasjen,
locations, artifact-active) ended mimalloc: the system allocator wins
wall outright on both datasets, not merely within noise, with a fraction
of the minor faults:

| dataset | arm | run | wall | phase12 | avg cores | phase12 minflt |
|---|---|---|---|---|---|---|
| north-america | mimalloc | `ee259d09` | 282s | 170.8s | 16.1 | 50.4M |
| north-america | sys-alloc | `001930af` | 269s | 155.0s | 17.9 | 17.6M |
| germany | mimalloc | `050f0de1` | 65s | 39.3s | 15.8 | 11.1M |
| germany | sys-alloc | `9399d48c` | 60s | 31.5s | 19.7 | 4.4M |

jemalloc measured at par with sys-alloc on germany (60s at pre-fix
76492b8) and does not pay for its dependency. mimalloc, libmimalloc-sys
and tikv-jemallocator were removed with their feature arms.

Stored baselines at the rip-out commit `4cd8496` (plantasjen, locations,
artifact-active, system allocator; sidecar values transcribed):

| dataset | run | wall | phase12 | assemble | phase12 peak anon | phase12 majflt |
|---|---|---|---|---|---|---|
| denmark | `c7413332` | 8.9s best-of-3 | - | - | - | - |
| germany | `e5e0cfa0` | 59s | 32.2s | 19.6s | 3.5 GB | ~700 |
| north-america | `b9d63821` | 276s | 156.4s / 17.7 cores | 102.3s | 4.75 GB | 12.3K |

Against the 07-14 regressed HEAD rows above: NA wall -11% with phase12
memory at a quarter and the fault storm gone; denmark takes the record
from 11.4s to 8.9s. Both runs still carry the serial provenance-hash
tail (the PHASE12_END segment reads the whole PBF once more), which is
now the largest non-pipeline cost at NA (~16s) - removed by the hash
overlap landing above; the stored rows at that commit are the
post-overlap baselines.

Stored baselines at the hash-overlap commit `eb1e36e` (plantasjen,
locations, artifact-active; sidecar values transcribed; NA and germany
are bench-1 per the NA-and-larger measurement discipline, denmark is
bench-3):

| dataset | run | wall | phase12 | ocean | assemble | phase12 peak anon | phase12 majflt |
|---|---|---|---|---|---|---|---|
| denmark | `c92b7529` | 8.5s best-of-3 | - | - | - | - | - |
| germany | `fcd3bde4` | 51.4s | 35.0s | 2.0s | 14.1s | - | - |
| north-america | `52cc955a` | 254.2s | 154.7s / 18.5 cores | 0.2s | 98.9s / 14.3 cores | 5.14 GB | 11,283 |

The PHASE12_END-to-OCEAN_START gap is 0.3-0.5s on every dataset
(`input_hash_join_wait_ns` 12-13us: the hash always finishes first),
against 12.4s at NA / 5.15s at germany before the overlap. Denmark
takes the record again, 8.9s to 8.5s; NA -7.9% wall, germany -13%
(bench-1, treat the germany figure as indicative to ~5%). NA peak RSS
5.76 GB whole-run - the buffered hasher adds nothing the sampler can
see.

The `52cc955a` sidecar also exposed the next serial tail: assemble
workers finished at t=235.3 but the run ended at 254.2 - ~19s of
symmetric rd+wr (14 GB each way at ~800 MB/s, `pmtiles_write_wait_ns`
18.8s) copying the tile-data temp file into the archive. Landed
2026-07-15 (commit follows this note): the writer adopts planetiler's
section layout (tile data at fixed offset 16,384, metadata + leaf dirs
appended after it, header + root patched into the reserved init
section), so tile data streams once, directly into a partial sibling of the output,
and finalize is rename-only. Riding along: the compressed root
directory now always fits the spec's first-16,384-bytes window (leaf
fanout doubles until it does) - NA's root was 19 KB before, past the
window. Gates: denmark regress vs the `eb1e36e` archive raw-equal on
all 1,296,999 tiles, elivagar verify PASS, JS pmtiles reader decode
confirmed; archive BYTES change by layout (offsets), so blessing-style
whole-archive hashes rotate, tile blobs do not.

Stored baselines at the writer-layout commit `bc71cf1` (plantasjen,
locations, artifact-active; NA and germany bench-1, denmark bench-3):

| dataset | run | wall | phase12 | assemble | note |
|---|---|---|---|---|---|
| denmark | `186b7627` | 8.8s best-of-3 | - | - | tail was sub-second here; noise vs 8.5s |
| germany | `3f042746` | 53.8s | 36.8s | 14.6s | pmtiles_write_wait 628ms -> 42ms |
| north-america | `1e058ff0` | 251.0s | 164.3s | 86.1s | tail ~19s -> 2.3s; root 19 KB -> 10.3 KB |

The decisive read is NA assemble: 98.9s -> 86.1s (-12.9s), with the
post-worker tail at 2.3s (`pmtiles_write_wait_ns` 2.27s, mostly leaf
gzip + the 31 MB trailing write). NA phase12 ran 164.3s against its
154.7s baseline in the same session - bench-1 variance on untouched
code - so the wall delta (254.2 -> 251.0) understates the tail win;
read the phase numbers, not the wall. The NA root-directory demotion
(leaf fanout 4096 -> 8192, root 10,564 B) fired exactly as designed.

Superseded rows (kept for delta reading):

| dataset | commit | run | wall | phase12 | peak RSS | note |
|---|---|---|---|---|---|---|
| denmark | `9b51e46` | `e18231c5` | 31.8s | 15.2s | 2.6 GB | pre pyramid-descent (ocean 11.8s) |
| denmark | `60fd209` | `1a6ca281` | 35.0s | 18s | 2.8 GB | pre prepass-overlap |
| norway | `95d6d52` | `38dcd3e8` | 171.1s | 131.1s | 4.1 GB | pre prepass-overlap |
| germany | `95d6d52` | `6fc97675` | 255.9s | 213.1s | 10.3 GB | pre prepass-overlap |
| germany | `9b51e46` | `15add85d` | 231.5s | 187.6s | 15.0 GB | pre pyramid-descent (ocean 10.8s) |
| germany | `9994e5f` | `fa3a8236` | 230.7s | 188.3s | 14.8 GB | pre P2 phase12 ownership rewrite |

Descent-era figures are plain single runs (not bench-3), so treat them
as indicative to ~10%, not verdict-grade. Germany is now re-measured
post-descent at `9994e5f` (`fa3a8236`, bench-3, verdict-grade): the
descent cut ocean 10.8 to 5.2s, but germany is phase12-bound (188s of
231s wall), so wall held at 230.7s (231.5 pre-descent). Spec 4 (Landings 1+2 +
convexity fix) took denmark from `9b51e46` 31.8s / ocean 11.8s to
`a0fca65` 26.4s / ocean 5.9s, and norway from `661cd1c` 160.1s to
`b26b335` 105.0s (phase12-dominated there; ocean 14.9 to 7.8s). Output
grew (+4% denmark, +8% norway after Brick 8's seam thinning): buffer-
strip coverage the old unbuffered z8 pre-split dropped, now emitted -
a rendering-correctness gain (edge polygons no longer pop at tile
borders), matching the ocean/planetiler/tilemaker convention.

The prepass-overlap landing (`9b51e46`, P0 of the perf backlog) cut wall ~9%
on both gates with byte-identical output, at the cost of germany peak RSS
rising 10.3 to 15.0 GB: the prepass hash sets now coexist with node-store
construction instead of preceding it. The norway row predates the overlap
(expect ~10-20s less wall and somewhat higher RSS when re-measured). The
P2 phase12 ownership rewrite (`c3c1520`, items 16, 22 reduced, 15 half 2)
then landed and is kept: rayon tasks own their PBF block and borrow tags,
emission goes through a per-worker arena, way resolution is gated to relation
members and matches, and `prepass_shared_nodes` builds `shared` from an exact
external merge-sort instead of an in-memory `seen` set. Germany bench-3
(`28e2b5b4`) fell to 180.6s wall / 142.8s phase12 / 11.1 GB peak RSS from the
`9994e5f` baseline - phase12 down 24 percent, wall down 22 percent, RSS down
25 percent, output regress-identical (denmark tol 0, germany counts
bit-identical).

The i_overlay extraction brought the polygon boolean engine in-tree in two
landings, both denmark-regress bit-identical at tol 0. The engine now lives at
`crates/lib/src/geometry/overlay/`. Landing 1 (verbatim i32-monomorphized port,
`659a187`) is dependency
removal at neutral wall; i_overlay stays only as the dev-dependency differential
oracle. Landing 2 (`e2284ec`, the de-churn: engine-owned scratch, CSR nodes,
two-level ring/shell pooling) cut the two hot boolean frames normalize_into +
intersect_rect_into from 8.1 to 6.3 GB combined exclusive alloc (-22%; alloc
`0433cbc1` vs baseline `546b9d58`), peak RSS 9.2 to 7.3 GB, denmark bench-3 wall
13.3 to 11.6s (`c1053012` vs `bcac01ad`). The spec's under-3 GB churn target
proved mis-calibrated - L1's monomorphization had already cut the pair from the
pre-port 15.1 GB to 8.1 GB, so ~6.3 GB is the floor from that kill list.
Landing 2's germany-locations effect, attributed post-hoc from sidecar
(`--compare a6d1cb9e f2b93719`, the only code commit in the interval): wall
84.5s at `8eaa8bf` to 51.8s at `4ceacd1`, all of it phase12 (67.1 to 34.2s,
-49%), with phase12 peak RSS 22.8 to 6.3 GB and avg cores 11.4 to 16.9 -
germany's polygon volume was allocator-bound and at 22.8 GB the 30 GB host
was under memory pressure, so the de-churn paid off far beyond its denmark
reading (13.3 to 11.6s).

That germany reading corroborates the 2026-07-14 allocator-commitment
regression (see the HEAD table above): it establishes on this host that
phase12 polygon churn alone can hold ~22.8 GB and put the machine into
memory pressure, and that the shape of the fix is de-churn. It does NOT
establish cause - `e2284ec` is inside the regression window, so the commit
that fixed germany then cannot be what broke both datasets since. The test
is the allocator A/B at HEAD, not a bisect; see the H3 void notice.

The injected-prepass wait-work (2026-07-11) landed two neutrality-claiming
commits while the pbfhogg producer is still being built: `430f28b` (way
membership resolved once at plan build) and `f683129` (dormant injected
way-members consumption plumbing; the spec it pre-landed is retired, see
git history). Gate readings, all plantasjen: denmark raw bench-3
17.0s (`1157a31a`) vs 16.7s at `430f28b` (`262d55f3`) vs 17.5s at `8eaa8bf`
(`928725a5`); denmark locations bench-3 11.7s (`9933e811`) vs 11.6s at
`e2284ec` (`c1053012`); germany locations bench 53.1s (`65e499f2`) vs 51.8s
at `4ceacd1` (`f2b93719`). Neutrality: raw regress `f683129` vs `430f28b`
zero-diff at tol 0 (1,326,395 tiles), locations regress `f683129` vs
`4ceacd1` zero-diff at tol 0 (1,296,996 tiles; that reference predates both
commits, so it spans the pair). The germany locations regress was attempted
and OOM-killed mid-decode (two 2.8 GB archives while pbfhogg builds competed
for RAM) and was judged redundant for a dormant-path landing: the injected
arm is unreachable on every existing input, so branch-level neutrality is
dataset-independent and denmark carries it. The spec's `verify pmtiles` gate
was unrunnable as written at the time - brokkr's verify resolved only
brokkr.toml-pinned pmtiles entries and this project pins none - and is
subsumed here by the full-decode zero-diff regress against a
verified-lineage reference. That resolution gap is closed as of 2026-07-25:
`verify pmtiles` now takes the standard dataset/variant/commit/file
resolver, so the gate is expressible for later landings.

The injected-prepass activation (2026-07-11, Brick 3 + Brick 4 in effect):
the pbfhogg producer (their `29e4eabd`) re-enriched denmark, germany, and
norway via `pbfhogg add-locations-to-ways --index-type external
--inject-prepass --compression zlib:6` over the same-hash indexed inputs;
the enriched files are registered as the `locations` variants (`20c8bd7`
denmark + germany, norway in the follow-up commit) and the dormant
consumption plumbing from `f683129` activates on them with no code change.
On-disk growth (honesty clause): denmark 525 to 532 MB (+1.3%), germany
5.5 to 5.6 GB (~+2%), norway 1.4 GB unchanged at GB rounding. Activation
readings, plantasjen at `20c8bd7`: denmark locations bench-3 11.7s
(`67474f0d`), wall level with pre-enrichment, `prepass_join` 490ns,
`relation_plan_*` 0, `way_members_marked` 84,249 vs the old exact plan's
78,275, way_index data 9.26 to 11.30 MB; semantic regress vs the
`f683129` archive zero-diff at tol 0 (1,296,996 tiles). germany locations
bench 50.2s (`da63d783`) vs 53.1s pre-enrichment - the win is the deleted
3.36s prepass-join stall; `way_members_marked` 1,064,174 vs 886,109
needed (1.20x), way_index data 112.3 to 146.9 MB = 1.31x against the
Brick 4 bound of 2x, peak RSS 6.55 vs 6.38 GB; features, tiles, and every
per-layer sort counter bit-identical to pre-enrichment; the germany
semantic regress was OOM-killed twice mid-decode under the old regress
engine (a tooling capacity limit, not a verdict) and was left resting on
counter identity - until the regress engine rewrite (`7178425`), after
which the pair completed: ZERO diffs across 827,010 tiles, ~36s, peak RSS
5.8 GB, so the germany activation equality is now proven semantically. norway is enriched and registered but unvalidated
here (no bench, no regress, by explicit decision); its pre-enrichment
baseline archive `norway-20c8bd7.pmtiles` (`525c553a`) is banked for a
later regress. The old locations files remain on disk unregistered.

The injected-pins landing (H2b, `acbe400`, 2026-07-11) consumed field-20
shared-node pins on the enriched path and deleted the global shared-node
prepass (net -626 lines). Readings, plantasjen, denmark locations bench-3
`acf5ea76`: wall 12.0s vs 11.7s pre-pins (noise), `way_pins_marked`
11,615,766, `phase12_plan_build_ns` halved (4.47 to 1.91 s thread-time,
block-local counting skipped), features +0.4%, output_bytes +4.4% (347.9 to
363.1 MB) concentrated in land +14.8% / streets +6.7% / water_polygons
+7.2% - cross-block junction retention paying its byte cost. Earcut oracle
clean (0 over threshold, 0 misattached) on ocean, water_polygons, and land.
The parent's <=2% wall / <=3% bytes keep bounds were defined on germany
locations, which is UNMEASURED (bench freeze by user decision) - those
verdicts are unread, denmark readings stand in. The displacement-percentile
diagnostic regress was killed after 30+ min: the first diff-heavy regress
ever run exposed the tool's cubic matched-feature path. The regress engine
rewrite (`7178425`, blob-pair spans + tiered passes) fixed that: the
identical denmark pair completes in 1.9s (was ~4-5 min), the diff-heavy
pins pair in 3.5s with the full report (9,983 differing tiles,
tolerance_moved 28,886, structural_moved 204,769; was unfinishable), and
the germany-scale pair in ~36s at 5.8 GB peak (was OOM). Post-rewrite
refinements (2026-07-12, four landings): streaming tier-2 fingerprints,
sparse min-cost residual matching, the run-preserving PmtilesReader with
per-run verify decompression, and legacy-oracle retirement - see git
history. The blessed denmark archive rotated to the paint-order build
(`blessed/denmark-506b9bc.pmtiles`, blessed 2026-07-12), so the standing
bare `brokkr regress` gate is current again.

The H5 ocean tile stream landing (`92ed329` + world-only activation
`b2e8f2c`, 2026-07-12) precomputes
the world's ocean into a durable PMTiles artifact and merges it into
assemble as run copies on world-covering runs. The world build itself
(plantasjen, one shot): data/ocean-tiles.pmtiles at 942.7 MB, 212.4M
addressed tiles, 9.2M unique blobs, 13.97M directory runs, 95.7%
deduplicated; unique-payloads verify PASS (9,208,945 group validations)
and unique-mode earcut clean over 17.7M polygons. Extract gates,
denmark locations: computed-path regress vs blessed zero-diff across
1,296,996 tiles at tol 0 (the canonical full-fill id change is
geometry-invisible), verify PASS, earcut clean, bench-3 12.5s
(`f005ae56` at `92ed329`) vs the 12.3s + 3% keep bound. The extract hybrid's
gate read 27 structural ocean diffs, one strictly interior (z8/121/81):
the pyramid's root/bisection structure depends on the piece clip
extent, so artifact-served interior tiles legitimately differ from
extract-computed ones. Adjudication: the human viewer gate judged the
artifact-active archive equivalent (displacements mostly 10-97 units,
the accepted seam-drift class), the hybrid stands, and the blessed
baseline rotated to the artifact-active build. Artifact-active denmark:
ocean phase 5.75s -> 1.87s (7,141 band features vs 1.39M computed),
wall ~9.8s plain-run vs 12.5s computed bench. Standing caveat: regress
gates assume the gate machine carries the same data/ocean-tiles.pmtiles
the blessed archive was built with.

The paint-order determinism landing (`a631b5f` + comparator optimization
`2c770c7`, 2026-07-11) made archives byte-reproducible and wired the
SortKey priority byte to paint-rank tables (land background-first,
streets kind-major). Gates, plantasjen, denmark locations: FOUR
independent full-pipeline builds across both commits hash to one archive
(`git hash-object eb6bd7c3...`) - reproducible builds achieved; semantic
regress vs the pins archive (`acbe400`) zero-diff across 1,296,996 tiles
(the reorder is invisible to content comparison); earcut oracle clean on
ocean and land; the new `verify` within-layer order check passes on all
tiles. Wall: the landed fused comparator read 12.9-13.0s vs the 12.0s
pins baseline (`acf5ea76`), breaking the +5% bound - entirely phase12
chunk-sort cost, as the spec review predicted. The adjudicated fix
(two-pass sort: bare key, then equal-key runs on a gathered 8-byte
big-endian osm_id prefix, full payload compare only on prefix collision)
brought it to 12.3s stored (`ba1db6a8`), +2.5%, within bound. A/B chain
for the record (forced, unstored): fused 12.9/13.0, two-pass unprefixed
12.6/12.7, by-key-only control 11.9, final 12.3/12.3. The residual
+0.3s is the intrinsic price of the determinism guarantee. Guarantee
scope: MVT + gzip (MLT was out of scope by that spec).

"reader" is the `assemble_reader_ns` counter: serial k-way merge reader time
inside the assemble phase. The Denmark reader value is from the instrumented
runs at the same code state (bench-mode counter not captured for `1a6ca281`).

History behind the Denmark row: the integer-clipping rewrite (ledger R21-R24)
and the ocean-perf restructure (R25 / spec 3) reshaped the profile wholesale -
ocean fell from 48.8s to 11.9s via parallel prologue + piece-by-zoom fan-out,
at the cost of RSS rising to 2.8 GB from 24-way parallelism under mimalloc's
non-purging arenas. Pre-rewrite Denmark was ~12.4s, but with the
earcut-broken geometry the rewrite fixed.

**North America is stale.** Both NA baselines predate the integer-clipping
rewrite (R21-R24), the ocean-perf restructure (R25 / spec 3), and the
shared-node prepass. For the record: raw 605s / 22.8 GB RSS at `8704b11`,
locations-on-ways 462.6s / 19.4 GB at `90ad2ef` (2026-03). At those RSS levels
NA does not reliably fit plantasjen's 30 GB alongside a desktop; NA runs are an
explicit user decision, never part of routine iteration.

Scale contrast worth knowing when picking a gate dataset:
- **denmark**: ocean/coastline-weighted at small scale; fastest iteration.
- **norway**: coastal-multipolygon stress (777K relations; single z14
  water_polygons features fan out to 22,460 tiles; ocean is 59% of sort
  records vs 10% denmark, 2% germany).
- **germany**: inland/way-volume stress (69.6M ways, 39.5M buildings);
  phase12 is 83% of wall.

## Microbenchmark baselines (plantasjen)

- node-store, 50M nodes (`cb2cd29`): build 1.7s, way-like 77 ns/lookup,
  random 394 ns/lookup
- pmtiles-writer, 500K tiles (`cb2cd29`): 164 ms

## Gate commands

Exact invocations for spec gates (per
`reference/technical-implementation-spec.md` clause 5):

```
brokkr bench --iterations 3 tilegen --dataset denmark   # default perf gate
brokkr bench --iterations 3 tilegen --dataset norway    # coastal/relation-heavy claims
brokkr bench --iterations 3 tilegen --dataset germany   # phase12/way-volume claims
brokkr results --compare A B --command tilegen  # diff commits A and B, paired per bench and params
brokkr results --compare A B --command tilegen --top 0  # same; hotpath pairs show every function
```

`--compare` pairs script-bench runs only within the same measurement kind
(timing, `--hotpath`, `--alloc`), so a hotpath diff is just a compare of two
commits that each have a `brokkr bench --hotpath` run. `--mode` excludes every
bench run; narrow with `--param` (e.g. `--param dataset=denmark`) instead. Both
sides must be clean-tree runs of the named commits.

Pick the gate dataset whose stress matches the claim; a change sold on
coastal-multipolygon cost is not proven on denmark alone.

## Reading rules

- **Keep/revert verdicts are read from `--iterations 3` (fastest of three),
  never a single `--iterations 1` run** (the typed spelling was `--bench 3`
  versus `--bench 1`). Single-run deltas under ~10% are within observed
  bench-to-bench variance; multi-run best-of deltas under ~5% are still
  suspect. A spec claiming a win states the expected bound up front and the
  verdict is read against that bound.
- **Hotpath mode ranks, it does not measure absolutes.** Wall-clock inflation
  from instrumentation was 15% (denmark), 17% (norway), 53% (germany,
  call-count-heavy) at `95d6d52`. Entries with tens of millions of calls at
  sub-microsecond averages are inflated the most; entries with large per-call
  work (tens of microseconds up) are mostly real.
- **Never read RSS from `--hotpath` or `--alloc` runs.** Per-call records
  dominate: norway measured 20.1 GB under hotpath vs 4.1 GB clean, denmark
  9.9 GB vs 2.8 GB. RSS comes from bench mode or plain runs only.
- **Alloc numbers before `95d6d52` are invalid.** The hotpath 0.14 to 0.20
  bump silently tracked zero bytes; older alloc profiles (e.g. the 2026-02
  "48.6 GB Denmark" figure) undercount and are not comparable to current ones.
- Timing percentages over 100% in hotpath reports are cross-thread seconds
  relative to wall clock, not errors.
- `ELIVAGAR_NODE_STATS=1` added a diagnostic scan inside `phase12_ms` and was
  never safe for bench timing. Deleted 2026-07-15: it profiled the node store,
  which only the raw path builds, and printed to a stderr that `--bench`
  discards - so it charged the runs whose output it could not reach. Numbers
  from runs with it set are still suspect for that reason.

### Reading sidecar counters

- `ocean_input_scan_ns` measures wall time for a successful ocean input
  capture, including file opens, alias checks, and reading and hashing
  each distinct shapefile pair. Tilegen captures computed and artifact-backed
  inputs during run resolution, ahead of any phase markers. In
  `ocean-build` the capture precedes `OCEAN_START`.
- `malloc_held_<boundary>` minus `malloc_live_<boundary>` is the number of
  bytes glibc retained for reuse at that boundary, according to `mallinfo2`.
  Historical mimalloc builds before the 2026-07-15 removal report current
  and peak committed bytes as `mi_commit_<boundary>` and
  `mi_peak_commit_<boundary>` via `mi_process_info`. `mallinfo2` saw only
  allocations handled directly by glibc in those builds. The committed-byte
  readings exposed the 2026-07-14 scratch-retention regression. Mimalloc
  was removed after losing the post-fix allocator A/B described above.
- `--stalls` divides cumulative blocked thread time in each category by
  run wall time. Concurrent waits can push the fraction above 100%. A
  reading of 430% means about 4.3 threads blocked on average in that category.
- `pmtiles_leaf_send_wait_ns` measures cumulative time spent sending completed
  directory leaves to the bounded compressor queue. It includes the cost of
  sends that complete immediately. `pmtiles_write_wait_ns` covers archive
  finalization in `write_to`, including any leaf sends made there.
- `assemble_writer_tail_ns` is wall time from the latest assemble worker's
  exit from its claim loop to the end of the ordered drain. It shows a
  writer that lags its producers once every slot is claimed, when the
  claim-window wait can no longer show it.
- With pbfhogg 0.5, its ordered reader could write `pipeline_decode_tasks`,
  `pipeline_reorder_high_water`, and `pipeline_*_wait_ns` into Elivagar's
  FIFO. Those decode waits appear alongside Elivagar's in `--stalls` on
  runs that recorded them. Elivagar uses a pbfhogg 0.6 invocation without
  an instrumentation sink, so its current sidecar omits those counters.
- In phase12, `phase12_drain_ns` is serial time spent handling results on
  the drain thread. `phase12_node_blocks_ns` measures node worker time
  summed across the pool, including, on the raw path, building each
  block's store segment (the ordered assembler's apply under its lock is
  outside it). `node_block_send_wait_ns` on the raw path includes waiting
  for an admission credit, which a block returns when the assembler
  applies it. `phase12_block_pins_ns` sums the per-block shared-node pre-pass
  across Rayon tasks (block-local pins only; under injected pins it
  measures nothing). It replaced `phase12_plan_build_ns` when way tasks
  stopped building per-way plans ahead of processing.
  `phase12_relation_tail_ns` measures elapsed wall time around the full
  relation pass, including its parallel work.
  `phase12_prepass_ns` is the relation prepass thread's elapsed wall time,
  I/O and pipeline waits included, emitted when the thread returns
  (failures too). It overlaps node work and `prepass_join_wait_ns`, so the
  two never add. Its blob filter reads positionally and skips the payload
  of every frame whose indexdata it rejects, so on an indexed input it
  reads the relation frames and the headers. Planet locations on bygg,
  one run each: under pbfhogg 0.6.0, which read rejected payloads,
  `prepass_join_wait_ns` was 28.3 s and phase12 332.2 s (`a5dd9362`);
  under 0.7.0 the prepass took 2.76 s, done 3.2 s into the run, and
  phase12 299.1 s (`a3060663`, stopped at `PHASE12_END`).

## Reference profiles (2026-07-06 campaign, commit 95d6d52)

The profiling campaign behind the current `notes/performance-backlog.md`
prioritization. All plantasjen:

| run | dataset | mode | headline |
|---|---|---|---|
| `13c024bb` | denmark | hotpath | intersect_rect_into 157 thread-s; ocean engine dominates |
| `081975b3` | denmark | alloc | intersect_rect_into 48.4 GB = 67% of tracked allocation |
| `4e62f519` | norway | hotpath | tier-2/relation stack: 528 + 595 + 614 thread-s; intersect_rect_into 721 |
| `cc14c34a` | germany | hotpath | process_raw_way 754 thread-s; prepass 79s serial; ring_is_simple_complete 110 |
| `38dcd3e8` | norway | bench | clean baseline row above |
| `6fc97675` | germany | bench | clean baseline row above |

Constants across all three datasets: `intersect_rect_into` is the top
geometry sink everywhere; the serial merge reader is 97-98% of the assemble
phase everywhere; the shared-node prepass is 7-79s of pure serial latency
scaling with way volume; the ocean phase itself is flat (11-16s) at every
scale measured.

## World ocean-build hotpath profile (2026-12-02, bygg 32 threads, 7d128f1)

`brokkr bench --hotpath --iterations 1 ocean-build`, run `40e46166`, clean
tree, completed with its report captured: 18.9 s instrumented wall. It ranks
the world artifact build after the ocean job tree and full-fill spans
landed. Thread-seconds, inclusive timers:

| function | calls | thread-s |
|---|---|---|
| ocean_range_job | 57,766 | 221.7 |
| simplify_pinned_vw | 22.35M | 65.5 |
| ocean_piece_job | 16,799 | 57.7 |
| normalize_into | 2.56M | 53.3 |
| intersect_rect_into | 37,775 | 35.4 |
| simplify_pinned_dp | 22.34M | 16.8 |
| encode_tile_into | 11.64M | 3.9 |

The job timers include the clipping, simplification and emission inside
them, so they give no exclusive descent cost. `intersect_rect_into` sums
every route that calls it; it is not the price of the boolean fallback
alone. The older world profile `436adaac` (plantasjen, before the job tree
and spans) is the pre-span comparison.

An earlier attempt, `4eaaa908` at `7040cf8` (before both changes), was
killed by signal 9 in assemble and wrote no report. Its last live sample
held 23.5 GB resident and 31.6 GB swapped, against the host's 32 GB RAM
and 32.7 GB swap partition, and swap was already near 21 GB when the ocean
phase ended. The clean same-era timing cell `782a9cf4` peaked at 18.2 GB in
ocean with no swap. That is consistent with the kernel OOM killer; no
kernel log was readable, and the source of the extra memory is
unattributed. It did not recur at `7d128f1`. If a hotpath run swaps again,
a shorter `HOTPATH_DRAIN_INTERVAL_MS` is a diagnostic experiment for a
lagging hotpath consumer, not a measurement of one; total call count alone
does not predict it (the run above made as many simplify calls without
swapping).

## E1 normalize fast-path close (2026-07-13, commit 65ae629, norway locations)

E1 added a strictly-convex/CCW/non-self-intersecting screen
(`is_perfect_ccw_convex`) on the single-contour arm of `normalize_into`, plus a
fall-through instrument, to test whether a cheap O(n) screen could skip the
segment-build + split-solver body on the "already perfect" fraction of calls.
Measured on a norway `--variant locations` bench at `65ae629`, the screen is
below its spec 0.30 proceed threshold and is CLOSED without landing the fast
path.

Instrument counters:

| counter | value |
|---|---|
| `normalize_screen_pass` | 5,282,144 |
| `normalize_screen_reject` | 14,118,318 |
| total single-contour calls | 19,400,462 |
| `normalize_screen_perfect_return` | 13,610,939 |

- `f = pass / (pass + reject) = 0.272` - below the 0.30 proceed threshold.
- pass + perfect_return = 18,893,083, a **0.974 ceiling** the strict screen
  captures only 28% of: the engine itself found perfect (returned
  `false`/untouched) on 13.6M of the rejected calls, so a looser but still
  exact classifier could in principle reach ~97% of calls.

Size buckets (n = outer vertex count):

| bucket | pass | reject |
|---|---|---|
| n3 | 82,732 | - |
| n4_8 | 4,923,309 | 4,445,750 |
| n9_32 | 276,069 | 7,631,905 |
| n33p | 34 | 2,040,663 |

93% of passes are cheap n4_8 solves; the expensive rings (n9_32, n33p) are
mostly rejected and mostly perfect-return. Weighting the pass fraction by
solver cost therefore sinks the flat 0.272 further, not toward the threshold.

Verdict: the strict-convex screen is mispriced - it proves the wrong predicate
(convexity, not the engine's exact perfect-input verdict) and captures a small,
cheap slice while the real cost sits in the rejected large rings. The 0.974
ceiling is a genuine opportunity, deferred to E1b (an exact perfect-CCW
classifier priced by avoided solver cost - see
`notes/planet-30gb-roadmap.md`). The per-call instrument is removed. Before
the workspace split, it consisted of `ScreenCounters`/`SCREEN` in
`src/debug.rs` and the screen invocation in
`src/geometry/overlay/port/simplify.rs`. The `is_perfect_ccw_convex` function,
its slow-body reference helper, and the soundness tests are retained under
`cfg(test)` as the predicate and gate for E1b.

## E1b exact perfect-CCW classifier close (2026-07-13, uncommitted Landing 1, norway locations)

E1b shadowed a conservatively-sound perfect-CCW classifier on every
single-contour normalize call. The slow solver still ran unconditionally, so
the measurement did not change output. The Norway locations hotpath run took
48.700s on the current host and retained its dirty-run sidecar. The shadow
classifier accepted 12,302,148 contours; its unsound-accept counter was zero.

| measure | thread time |
|---|---:|
| avoided slow-body time on accepted, slow-false calls | 13.651s |
| always-paid O(n) screen | 2.395s |
| O(n^2) distinctness and pair scan | 36.169s |
| total classifier cost | 38.564s |
| net avoided minus cost | -24.914s |

The cumulative cutoff cannot make this positive: the full scan is already
25.0s slower than the solver work it would replace, and the required proceed
bar is positive net plus at least 6.5s, five percent of the pre-instrument
Norway `normalize_into` baseline. E1b is CLOSED. The Landing 1 classifier,
timers, sharded counters, and shadow wiring were removed; the prior
test-only strict-convex predicate and slow-body soundness reference remain.
No Landing 2 production skip was attempted.

## Terminal normal-form skip (2026-12-02, bygg 32 threads, denmark locations)

Every OSM polygon is normalized at the pyramid root, and every cell
normalizes its fragment again after rescale and simplification. At z14
the OSM policy is an identity: shift zero copies points verbatim, the
tolerance is zero so neither DP nor window thinning runs, and the convex
admission is off. For a root shape that took the port's perfect,
correctly wound single-contour path and then met only identity cuts, the
second normalization returns the same ring from the same start, so it
was pure cost.

The polygon now carries a normal-form certificate. It is minted only on
that perfect path, kept by verbatim identity copies and retags, and
cleared by every cut that builds new rings. A z14 cell at an identity
zoom encodes a certified fragment directly after the inclusive area test
`clean_ring` would have applied. A unit test checks the fixed point on
seeded rings: renormalizing a certified ring yields the same vertices
from the same start, certified again.

Split with temporary hotpath timers, before the change (`383d3893`):
`normalize_into` ran 11.63M times. 11.56M were single contours (10.56 s
summed), of which 11.16M took the perfect path. 69K were multi-contour
(1.13 s). By caller, the root made 4.55M calls (5.26 s), z14 cells 5.06M
(4.71 s), and cells below z14 2.02M (4.02 s). After the change
(`183913e0`), z14 cells made 0.60M calls (1.11 s): 4.46M, 88 percent, were
skipped. `emit_polygon_feature` fell from 25.6 s to 21.4 s summed, since
the skip also avoids the rescale copy and edge flags. Wall time, best of
3 without timers: 3090 ms at 93f49c0 (`49caed98`) and 3049 ms with the
skip (`f9c709b7`, dirty tree). `regress --raw-exact` against the
previous archive found no differing tile.

The broader rewrite was weighed and refused: retained topology with
exact classifiers ahead of the normalizer. The perfect-path check is
already the validator, and E1b priced an exact classifier at a loss.
Multi-contour work is 1.1 s. Below z14, DP runs first, so a skip needs
validation of changed chords, containment and traversal. Ocean pieces
that arrive normalized are re-normalized at the root, which costs 68 ms
on denmark, and skipping that pass could restart rings in the durable
artifact.

## Ocean pyramid job tree (2026-12-02, bygg 32 threads)

Each ocean pass used to run in two stages. A preparation stage took each
piece of 1024 or more vertices on one worker, placed it on its roots, and
expanded cells largest-first, aiming at 16 items with no cell above the
bottom zoom holding more than 8192 vertices, emitting every expanded cell
as it went. The
collected items then went to a parallel stage. Temporary timers on
computed-ocean denmark (`--tilegen shapefiles`, 9.2 s wall with timers)
showed that the preparation stage was the critical path, not the descent.
High pass: preparation 3.81 s wall for 49.5 core-s summed, the slowest
piece (1.02M vertices) alone 3.81 s, of which root placement was 1.32 s
(normalize 0.52 s, range bisection about 0.8 s). The parallel stage that
followed took 0.65 s (20.5 core-s, longest item 25 ms). Low pass: one
153,759-vertex unioned shape took 796 ms in preparation, 33 ms of it
root placement, and the rest of the pass took 15 ms. In the same run the
slowest single OSM relation emission was 39 ms (25,370 relations, 2.9 s
summed) and the slowest way 3.3 ms, so no OSM polygon makes a tail.

Each pass is now one job tree in a `rayon::scope`. A piece's first job
places it on its root range. From there, every range half and every
child cell over 8192 vertices is handed out as its own job, spawned when
the job that cut it finishes. Smaller cells descend inline. Output is
unchanged because every cut reads the batch of its parent, inline or
handed out, and the sort orders records. The scratch is chosen by a job's
input: whole small pieces and cells within the handoff size use the
worker's scratch for the pass, while root placement, range jobs and larger cells
run on a scratch dropped with the job, as the old preparation's scratch
was. OSM emission runs the same traversal with handoff off, in its old
visit order, and no longer collects every root before descending.

Before and after, best of 3, computed-ocean denmark: 7949 ms at b951c9a
(`ee4609bc`) and 6455 ms with the job tree (`3d6b475b`, dirty tree), peak
RSS 4.91 to 3.75 GB. World `ocean-build`, one iteration: ocean phase 27.2
to 21.1 s, wall 84.7 to 78.6 s, peak RSS 18.3 to 13.0 GB (`782a9cf4`,
`f1f3076b`). The rewrite both drops the collected frontier of every piece
and changes which scratch holds what, so the memory fall is measured, not
attributed. The job queue has no budget. `regress
--raw-exact` found no differing tile on computed denmark or on the rebuilt
world artifact, so `OCEAN_POLICY_VERSION` did not move. What remained
serial was one piece's normalization and the cuts on its deepest range
path; the sibling cuts on that path are handed out since (see "Joined
ocean passes and handed-out sibling cuts").

## Ocean full fills are spans, not sort records (2026-12-02, bygg 32 threads)

An ocean cell whose buffered rect a piece covers completely makes the cell
and every descendant to the pass bottom a full tile, and every full tile
carries the same record: the buffered square, the canonical fill id, no
attributes. These were one sort record per tile. On world `ocean-build`
they were 200.74M of 223M ocean records (3.82M spans once swept), and on
computed denmark 1.12M of 1.42M (34,031 spans). Each was spilled, merged,
encoded and compressed one tile at a time, and almost all of them encode to
the same payload per zoom.

The ocean pass now reports a full subtree as one tile-id range per zoom (the
PMTiles Hilbert curve is hierarchical, so a cell's descendants at each
deeper zoom are one contiguous block) and sweeps the ranges into disjoint
spans with a copy count. Assembly serves the spans beside the sort records,
as it serves artifact runs: it appends the copies to each tile it encodes
inside a span, after every drained record (ocean is the last layer and the
fill sorts last in it), and writes the rest of each span as runs of a
fill-only payload encoded once per zoom and copy count by the run's own
encoder. OSM full fills stay per-tile records: 0.015 percent of denmark's
sort records.

Best of one, HEAD `c0f2d0f` against the dirty tree, world `ocean-build`:
73.9 s to 18.0 s wall, ocean phase 16.9 to 13.5 s, assemble 56.8 to 4.4 s,
sampled peak RSS 12.6 to 8.1 GB (`be785542`, `f0fea55a`). Computed denmark,
best of 3: 5.11 to 4.81 s, assemble 768 to 514 ms, ocean phase unchanged at 2.9 s
(`6ed4e19f`, `f751fa99`). The rebuilt world artifact is byte-identical to
the one before (`cmp`), `regress --raw-exact` finds no differing tile on
computed denmark, and the standing gate passes, so `OCEAN_POLICY_VERSION`
did not move. Past the dedup cap a fill-only payload is stored once per run
rather than once per tile; the world artifact never meets that case.

What the ocean phase now costs is pyramid geometry, which no change to how
its output travels removes. Moving the fragment records out of the sort as
well, into a producer owned by output partition, was refused: after this
the world build's sort and assembly together are 4.4 s, and sort partitions
are contiguous tile-id ranges, mostly within one zoom, so a per-partition
producer would repeat a piece's descent for every partition it reaches.

## Where overlay engine memory sits (2026-12-02, bygg 32 threads, 3ba1db7)

The overlay engine keeps segments, split marks and fragments, fill bytes,
links, sorted ends, CSR nodes, extraction buffers and binder segments as
separate arrays in one scratch, all retained at once although they are
used in sequence. Replacing them with compact vertex storage, indexed edges
and a contour arena was proposed and refused on this measurement. A
temporary probe summed `Vec` capacities over every live engine after each
extraction (scan trees and the collinear simplifier not counted; active
and parked engines not separated):

- World `ocean-build`, low-zoom union: one engine, 517 MB at 1.70M links
  (split 253, graph 149, extraction 65, segments 50 MB). The union engine
  is dropped when the union returns.
- World `ocean-build`, high pass, highest reported snapshot: 2.34 GB over
  all engines, of which 1.84 GB in the contour pools and about 0.5 GB in
  every engine-owned array together (split 0.21, graph 0.17, segments
  0.10, extraction 0.03 GB). The pool term rose across every snapshot.
- Computed-ocean denmark, OSM phase: never above 32 MB for all engines.
  Ocean high pass: 0.90 GB, largest engine 281 MB at 1.11M links.

So the representations are not where the memory is; pool retention is
(see the next section). The extraction loop also re-ran the rule's
inclusion filter over links that were already filtered by that rule; it
now resets the visit states.

## Bounded contour pools and pass-owned ocean scratch (2026-12-02, bygg 32 threads, 354f5e3)

Two pass-level counters, `ocean_parked_pool_bytes_z<first zoom>` (sum over
workers) and `ocean_parked_pool_bytes_max_z<first zoom>` (largest
worker), report what the ocean worker scratches pool once a pass has
drained. At `354f5e3` the world high pass left 5.06 GB in them (`b9203c52`):
30.7M pooled contours of about 10 points each (2.36 GB of points), 29.9M
pooled shells (0.74 GB of ring slots) and 1.96 GB in the pool vectors'
own backing, with batches at 3 MB. The cause was count, not size. Jobs cut
on one scratch are recycled on another, so a long-lived worker scratch
admitted more buffers than it ever handed out. The thread-local scratches
also lived on the global Rayon pool for the whole process, through
assemble. Two experiments failed. Trimming only pooled contour points to
16 MB per worker at park-back still left 3.04 GB and cost 1.4 s of wall
(`204e629b`). Best-fit selection in the pool scan took about 60 times
longer per run, because every take scanned a million-entry pool.

The contour pool now keeps two bounded caches, one for contours and one for
shells. Each has a slot count, which its backing vector does not grow
past, and a byte bound on summed buffer capacity. A recycled buffer that
does not fit is freed. Empty batch pools stay unbounded (3 MB of the
5.06 GB). The bound applies at the
pool's only admission point, so it covers every scratch, OSM included. The
ocean pass owns one scratch slot per Rayon worker of the pool that runs it.
A job checks the slot's scratch out and puts it back, and the slots drop
when the pass's job tree drains. Nothing a pass pools outlives the pass.

World `ocean-build`, one iteration each, against `b9203c52`: pools after
the high pass 5.06 GB to 71 MB (largest worker 3.4 MB), ocean-phase peak
RSS 8.18 to 5.19 GB, assemble-phase peak 9.28 to 5.86 GB, wall 17.5 to
17.1 s (`d47b00ca`, dirty tree). The rebuilt world artifact is
byte-identical (`cmp`), computed denmark is `regress --raw-exact` clean
against `354f5e3`, and the standing gate passes.

## Joined ocean passes and handed-out sibling cuts (2026-12-02, bygg 32 threads)

The two ocean passes ran one after the other. On world `ocean-build` at
`eab0515` (`736db313`, 16.9 s) the low pass took the first 4.6 s of a
13.2 s ocean phase: a serial union to 0.94 s, then a job tree that kept
about one core busy for two seconds and a few more until it ended. A run
with temporary timers at `7d128f1` had attributed the stretch to one
1,681,041-vertex unioned piece whose four children were cut back to back
on one worker (427, 402, 370 and 369 ms), then an 838,744-vertex child
cut four times the same way. The high pass then held about 30 cores for
8.3 s.

Two changes, both output-neutral:

- The passes run under one `rayon::join`, sharing one spill coalescer and
  so one spill budget. Each keeps its own pieces, scratches, feature ids
  and fills; their zooms are disjoint, so their sort keys never tie, and
  the chunk a record lands in already depended on the schedule between
  jobs of one pass. Failures are reported in pass order, then the
  residual write's, and chunks are adopted only when every pass and the
  write succeeded.
- A range or cell batch over the handoff size (8192 vertices) is no
  longer cut by its own job. Each owned half or child is handed out as a
  pending cut of the shared batch, which the job that runs it cuts on its
  own scratch and then traverses as before. The last cutter frees the
  batch. A cut is a function of the batch and the rect alone.

World `ocean-build`, one iteration each: 16.9 to 13.2 s wall, ocean phase
13.2 to 9.3 s at 20.7 to 30.6 average cores, ocean-phase peak RSS 5.33 to
5.00 GB (`736db313`, `4abd15db`, dirty tree). With the cut hand-out
disabled the build is also 13.2 s (`f5002ff6`): the joined high pass
hides the low pass's chains. Artifact-active denmark, best of 3: 2646 to
2315 ms, ocean phase 813 to 461 ms, ocean peak RSS 1.26 to 1.30 GB
(`3a910fb0` at `eab0515`, `7e201f37`); without the cut hand-out 2444 ms
(`bd668e14`), so on an extract both changes pay. The rebuilt world
artifact is byte-identical (`cmp`), computed denmark is `regress
--raw-exact` clean against `354f5e3`, and the standing gate passes.

## E3 rect-clip pooling close (2026-07-13, REVERTED, denmark locations)

E3 pooled the descent rect clip (`clip_shape_rect_fast` /
`clip_ring_half_plane_multi`), threading `IntEmitScratch` in and recycling
contour lists and component shells across the four half-plane passes instead
of allocating fresh per call. It won its churn gate decisively but failed both
perf gates, so it is CLOSED as regressive and its code has been reverted. The
engine sits back at the pre-E3 state.

Alloc pricing (Brick 0, baseline commit `32bda50`): `clip_ring_half_plane_multi`
14.9 GB + `clip_shape_rect_fast` 4.1 GB = **19.0 GB combined exclusive
allocation**, far above the spec 1.0 GB proceed threshold - so the item
proceeded to the rewrite.

The pooled rewrite (Brick 1) landed at commit `d1f26b6`. Post-change alloc:
`clip_ring_half_plane_multi` 14.9 -> 2.5 GB and `clip_shape_rect_fast` below
1.0 GB, roughly 3 GB combined - an **82 to 87 percent churn reduction**,
clearing the 80 percent gate. Total run churn 571 -> 554 GB. Output was
byte-identical: `brokkr compare-tiles` reported plus 0 percent on every layer
and every zoom z0 to z14 (both archives 1,296,996 tiles), and the earcut oracle
was clean (0 over threshold, 0 misattached).

The perf gates failed. Bench baseline `34b3e7cc` at `32bda50` vs post-change
`beaa3cbc` at `d1f26b6` (best-of-3, same host):

| gate | before | after | delta | verdict |
|---|---|---|---|---|
| wall | 13,400 ms | 14,300 ms | +6.7% | FAIL (noise band ~5%) |
| peak RSS | 3.54 GB | 4.36 GB | +23% | FAIL (gate 2%) |
| retained memory (alloc, end of run) | 161 MB | 1.2 GB | +7.4x | corroborates |

Verdict (codex xhigh adjudication): REVERT. The RSS regression is per-worker
shared-pool retention growing to the fattest tile - the exact input-scaled
retention pattern the roadmap already deleted twice (the per-thread
AssemblyScratch pool and the ocean PyramidScratch pool, both removed in favor
of per-item scratch with large RSS wins and unchanged wall). E3 reintroduced an
abandoned architecture. The larger-dataset argument does not rescue it: bigger
datasets give MORE opportunity for an outlier tile to poison every worker's
pool, so an NA or planet bench would only be testing a known unbounded-retention
mechanism against the 30 GB objective - so `d1f26b6` was NOT benched on NA and
the campaign did NOT restart from Brick 2.

The lasting value: the 19 GB churn surface is real evidence that the descent
rect clip deserves a STRUCTURAL fix, not indefinite pooling. The roadmap E2
direction (flat point and range storage at the engine boundary) is the aligned
answer - it removes the copy, the linear pool scan, and the recycle protocol
rather than retaining their capacities. If rect-clip churn is revisited, it
should be as a new item under E2 or an E3b that specifies a bounded
retained-byte budget BEFORE implementation, started from the pre-E3 code state,
not from this pooled design.

## Corpus digest gate calibration (2026-07-15, commit a8c4f84, denmark locations)

The oracle-discipline readings that promoted `elivagar corpus check` from
advisory toward gate duty (spec A of the corpus plan; the gate stays
formally advisory until spec C rotates the standing gate). Baseline archive:
`data/tilegen/denmark-a8c4f84.pmtiles`, clean build, artifact-active at
ocean policy 2. Committed baseline: `corpus/denmark/` - contract.json
1,597 B, digest 949 B, leaves 10,799,001 B (the ~11 MB the spec predicted;
proceed threshold was 32 MB).

Both directions, all six readings exactly as pinned:

| reading | expectation | result |
|---|---|---|
| self check | PASS exit 0 | PASS, 1,296,999 tiles / 166,365 unique, 2,156 ms |
| regzip control (byte-different, semantically equal; 378,353,776 vs 377,793,332 bytes) | PASS exit 0 | PASS, 2,175 ms |
| mutate drop-tile 5/16/9 | FAIL exit 1 naming the tile | `zoom 5 tiles 11->10`, `removed 5 16 9` |
| mutate nudge-geometry 5/16/9 | FAIL exit 1 naming the tile | `changed 5 16 9` with old->new hash |
| mutate layer-version 5/16/9 | FAIL exit 1 naming the tile | `changed 5 16 9` with old->new hash |
| stale-artifact archive `denmark-bc71cf1.pmtiles` | REFUSE exit 2 on contract | `contract mismatch: config.ocean.artifact_key.policy_version` |

Check cost on denmark: ~2.2 s for the full 1.3M-tile decode+hash - cheap
enough to run per landing.

The owed `write_to` neutrality read (landing 3 touched
`PmtilesWriter::write_to` via `set_metadata_verbatim`): pmtiles-writer bench
`1279120b` at ecef3b8 (pre) 6,411 ms vs `e0faaadb` at a8c4f84 (post)
6,560 ms - +2.3% on a ~6.5 s bench, inside the noise band; neutral. No
recent comparable baseline existed (the March rows predate the writer-layout
rewrite), so these two rows are also the fresh microbenchmark baseline pair.

## SVG corpus render core calibration (2026-07-15, commit 41a953a, denmark locations)

The spec-B gate readings, run by the orchestrator after the landing:

- **Differential ring-grouping oracle**: `elivagar corpus rings` vs the
  independent `scripts/validate/ring-grouping-oracle.mjs`, both over the
  full `denmark-a8c4f84.pmtiles` (1,296,999 tiles): dumps byte-equal at
  59,464,966 bytes each. The Rust classifyRings port and the Node
  implementation agree on every polygon in the archive.
- **Determinism gate**: `corpus render-manifest` run three times against
  the same archive; renders two and three byte-identical across all nine
  manifest SVGs (sha256-compared). The committed corpus only changes when
  content changes.
- **Tier-2 FIRES**: a `nudge-geometry` mutant at z7/68/39 (an unfiltered
  manifest entry, so the first-encoded-layer mutation is visible) renders
  a canonical SVG that differs from the committed corpus file; the same
  mutant fails tier 1 first through `corpus check` (`changed 7 68 39`),
  which short-circuits before tier 2 by design - tier 2 is the human
  layer, never an independent detector.
- **Tier-2 CLEARS**: the regzip control renders byte-identical to the
  committed corpus file, and the full `corpus check` on the regzip
  archive passes tiers 1 and 2 in 2,376 ms.
- **Wire-order regeneration**: the step-5 wire-order fix changed 5 of the
  9 committed SVGs (the multi-component tiles the pre-fix
  component-order renderer had grouped differently); the corrected
  baseline is committed with these readings.
- **Human calibration pair**: `corpus render` of z5/16/9 from the
  preserved stale-artifact archive (`denmark-bc71cf1.pmtiles`,
  contract-free path) vs the committed clean corpus tile - 33,375 vs
  39,583 bytes, differing exactly where the 2026-07-15 ocean spike lives.

## Standing gate rotation (2026-07-15, spec C teardown)

`brokkr bless`/`brokkr regress` and `datasets.denmark.blessed` were removed.
The corpus check became the standing output gate, following the digest
gate calibration at `a8c4f84` and render-core calibration at `41a953a`; its
denmark cost is about 2.2 s. The committed corpus baseline supersedes the
07-15 re-bless-pending-user-decision thread. (Spelled `elivagar corpus
check` until the 2026-07-24 corpus redesign, then `brokkr pmtiles-corpus
check` while the gate was native brokkr code; the standing spelling is now
`brokkr run corpus check`, the in-tree `crates/corpus` binary.)

## Low-zoom ocean union (2026-07-19, OCEAN_POLICY_VERSION v3, denmark locations)

The corpus z2-x2-y1 finding (human layer, day one): band-computed low-zoom
ocean rendered seam wedges and dropped fragments on the source split grid.
Root cause was per-piece pyramid descent of the pre-split osmdata cells -
independent per-cell VW simplification plus per-fragment min-area drops -
NOT a band-vs-artifact difference: 1,363 of the committed corpus tile's
1,421 non-grid coastline edges were bit-identical in the v2 artifact's
z2/2/1, so the artifact carried the same defect and "serve artifact content
at low zoom" was rejected as a fix. Landing: union the z0-z7 pass's pieces
before descent, always split the passes (full-only spelling now serves both
passes from the full shapefile), policy v2 -> v3. Design critiqued pre-code
by codex-xhigh (six findings, all folded: pass-orchestration bug, ring-cap
gate, defect-level tests, mosaic invariant, union resource counters,
`ocean_pieces` semantics).

Readings at the landing, all on plantasjen:

- **Union cost**: denmark band 394 pieces (153,103 v) -> 361 shapes,
  69 ms; world (`ocean-build`) 14,282 pieces (1,749,806 v) -> 2,106
  shapes, 1.03 s. Counters `ocean_union_*` now record this per run.
- **Defect metric** (z2/2/1, canonical render): 73 subpaths -> 10;
  128px-lattice-aligned edges 283 (16.6%) -> 11 (0.9%, the bbox clip
  line). Ocean features in the tile: 71 -> 2.
- **Earcut oracle**: green pre- and post-fix builds, all zooms, 0 over
  threshold, 0 misattached (1.27M tiles).
- **Ring-cap census** (`ring-cap-census.mjs`, new gate: 0 polygons over
  MapLibre's 500-ring clamp): denmark union zooms max 305 rings (z7);
  world artifact union zooms max 352 (z7). All offenders are full-pass
  (z8+) features untouched by the union: the denmark pair (z9/285/148
  feat 10: 510 rings, z9/286/147 feat 4: 602) is bit-identical pre- and
  post-fix, and the world artifact adds z10/546/260 feat 1 (725 rings).
  Both world offender tiles were already over the cap in the DP-era
  2026-07-12 artifact (z10/546/260: 628 rings, z9/286/147: 544), so the
  class spans simplifier generations and is out of this landing's
  scope. MapLibre silently drops the hole rings beyond 500 in those
  three polygons today; the follow-up is tracked in the roadmap note.
- **Determinism**: two full denmark builds of the same dirty tree
  sha256-identical (687ff258...).
- **Contract guard**: `corpus check` of the v3 build against the v2
  baseline refused exit 2 naming `config.ocean.artifact_key.policy_version`.
- **Regress attribution** (v3 vs 8b7c4a0): 154 changed tiles of
  1,296,999; every diff ocean-layer z0-z7, zero z8-z14, zero other
  layers, zero attr changes. Displacements bounded (max 5,129 units at
  z7 = merged-feature reorganization, not drift).
- **`elivagar verify`**: PASS, both builds.

The corpus rotation (`bless --rotate` + `render-manifest`) runs against the
clean rebuild of the landing commit - bless refuses dirty builds.

## Corpus redesign recalibration (2026-07-24, gate native in brokkr)

The corpus redesign moved the gate machinery into brokkr (elivagar
`0129ef3`, corpus and regress subcommands removed; brokkr links the crate
and owns the hash, fold, gating policy, render core, mutate, and verdicts).
Full acceptance readings on plantasjen, all against the UNCHANGED committed
`corpus/denmark/` baseline - the a40c077 rotation was never re-blessed, so
the committed leaves and SVGs served as the parity oracle for the ported
code:

- **Digest parity, existing archive**: native check on
  `denmark-locations-3344eaa.pmtiles` (built by pre-redesign elivagar)
  exit 0, 1,296,998 tiles / 166,347 unique matching the committed digest
  line, zero corpus diff.
- **End-to-end at the redesign commit**: fresh
  `brokkr tilegen --dataset denmark --variant locations` at `0129ef3`
  (10.6 s), then native check: exit 0, same counts. New producer, new
  judge, old baseline - all three agree.
- **Calibrands** (mutants of the 0129ef3 archive, tile 14/8764/5132):
  drop-tile FIRED exit 1 naming `removed 14 8764 5132`; nudge-geometry
  FIRED exit 1 naming the changed tile with old and new hash;
  layer-version FIRED exit 1 likewise; regzip CLEARED exit 0 through both
  tiers (digest and SVG staleness).
- **Ring-grouping differential oracle**: `brokkr pmtiles-corpus rings` on
  the 0129ef3 archive byte-equal (`cmp`) to
  `scripts/validate/ring-grouping-oracle.mjs` over all 1.3M tiles.
- **Render-port fidelity save, recorded as the gate save it was**: the
  first native check run exited 3 with two manifest SVGs stale (z12, z14)
  under a passing digest. Cause: the ported render core emitted features
  in wire order - the missing `compare_detail_features` canonical sort
  (plus attr/component canonicalization the old decoder did internally).
  The committed SVGs were the correct side; the fix went into brokkr's
  render port and staleness cleared with zero corpus changes. The
  subordinate-staleness pipeline ordering held: the digest verdict was
  never masked.

Same-day follow-up readings after brokkr's regress/compare-tiles port
went native (brokkr `c1a49b1`-era):

- **Native regress, known-clean pair**: `brokkr regress` on the
  `0129ef3` archive against `3344eaa` - exit 0, 1,296,998 identical
  tiles, zero diffs in every class, all 166,348 blob pairs resolved in
  the raw pass (19 ms). Counters now report in-band; the FIFO emission
  was dropped deliberately (brokkr is the drain process).
- **dump_overlays off-by-one, verified pre-existing**: the port found
  the old overlay dumper iterating `start..=end` over spans that are
  half-open (`PairSpan::tiles = end - start`, coalescing on
  `last.end == start`), rendering one unchanged tile past every
  differing range and burning an `--overlay-max` slot on it. The bug
  was in the shed elivagar code, not introduced by the port; the port
  fixes it. Attribution-only surface, no verdict ever affected.
- **Native compare-tiles**: full per-zoom/per-layer census on the same
  pair, identical counts both sides; the `cmds` column became `verts`
  (it decodes through `tile_detail` now, tolerant mode).
- **Bless guard**: bless-without-`--rotate` on the digest-equal fresh
  archive refused exit 1 (`rotation requires --rotate`), zero corpus
  writes.
- **Example retired**: `examples/compare_tiles.rs` deleted from
  elivagar - its only caller was the shell-out wrapper this port
  replaced.

The streaming hash definition is frozen: it is the meaning of every
committed leaf, so any semantic change to it is a corpus-rotation plus
recalibration event, never a quiet edit. Recalibration triggers and the
two-leg drift mechanism live in `reference/corpus.md`.

## Ring-cap partition (2026-07-24, OCEAN_POLICY_VERSION v4, denmark locations)

MapLibre's classifyRings clamps `EARCUT_MAX_RINGS = 500` per CLASSIFIED
POLYGON - an outer plus its following opposite-wound holes - not per feature,
and silently drops all but the 500 largest rings past it. The three offenders
carried over from the v3 landing were single many-holed ocean polygons:
feature-probe on `denmark-locations-da6995f.pmtiles` showed z9/285/148 to be
ONE outer of 896 vertices spanning the buffered tile plus 509 holes, so no
regrouping or merge-side change could help. Emission now bisects an over-cap
normalized shape's buffered tile rect - longer axis, ties to x, halves closed
at the shared integer cut coordinate - and recurses until every piece fits
under the cap. Clipping runs at min-area 0 (island survival was decided by
`normalize_into` upstream); a piece still over the cap in an indivisible rect
is a hard error, not an emission. Spec: ring-cap-partition-spec, critiqued
pre-code by codex-xhigh (14 findings); the spec note was deleted after the
landing per convention and lives in git history.

Readings at the landing (`b6b6844`), all on plantasjen:

- **Bench, unchanged**: pre `brokkr tilegen --bench 3 --dataset denmark
  --variant locations` 10,100 ms best-of-3 (`8023d844`, at `b4f4390`); post
  10,100 ms (`06d5f2d4`). Same best-of-3 to the recorded resolution - the
  partition executes on two shapes in the whole world.
- **Ring-cap census, both directions**: FIRES on the pre-landing archive
  (`ring-cap-census.mjs ... all`, exit 1, naming exactly `ocean z9/285/148
  feat 10: 510 rings` and `ocean z9/286/147 feat 4: 602 rings`); CLEARS on
  the post-landing archive and on the rebuilt world artifact
  (`ocean-tiles.pmtiles ocean --unique`, 9,175,064 unique payloads, max 500
  rings at z9, 0 over cap). That is this landing's both-direction
  calibration.
- **Coverage preservation** (what the census alone cannot show - a fix that
  DELETED the excess holes would clear it too): the partition's pieces XOR
  to zero area against the original shape, refereed by the `i_overlay`
  dev-dependency rather than the in-tree engine doing the split
  (`ring_cap_partition_preserves_coverage`).
- **Earcut oracle**: 0 over threshold, 0 misattached on EVERY polygon layer,
  pre and post, denmark (1.3M tiles) and the world artifact (9.18M unique
  payloads). Layer coverage is what the new `all` argument buys; both
  instruments gained it first, calibrated by the ocean block of an `all`
  scan being line-identical to the single-layer run.
- **Corpus preflight**: bless-without-`--rotate` on the fresh archive
  refused exit 1 naming `config.ocean.artifact_key.policy_version` and
  exactly two changed leaves, z9/285/148 and z9/286/147. No third tile.
- **The renderer's clamp, measured not assumed** (`data/ring-cap-evidence/`,
  canonical renders - plain `elivagar svg` cannot show this defect, and
  OpenLayers keeps every ring). Rings in the ARCHIVE versus rings the
  pre-landing render draws: z9/285/148 526 vs 516, z9/286/147 621 vs 519.
  Each shortfall is exactly that tile's offending polygon's excess over the
  cap (510-500 = 10, 602-500 = 102), which is what establishes that the
  canonical renderer ports the clamp rather than merely differing. Post
  landing the two agree (521/521, 621/621) and z10/546/260 goes 501 -> 723
  drawn. Post ring totals sit slightly under the unclamped originals (526,
  621, 726) because a hole straddling the cut is absorbed into the pieces'
  outer boundaries as a notch on each side - ring count drops, covered area
  does not, which is what the XOR test pins.
- **Human visual gate, CLOSED** (2026-07-24, the standing ocean gate per
  AGENTS.md "Oracle discipline"): two islands visible in the post renders
  and absent from the pre renders, adjudicated by the human on the canonical
  SVGs, and the post archive confirmed clean in MapLibre itself. This is the
  reading no aggregate measure supplies - and MapLibre is the consumer whose
  semantics define the defect, so it is the one that closes it.
- **The partition cut in SVG and MapLibre.** The post-landing canonical
  SVGs show a faint vertical hairline at local x = 2048, where the two
  closed clipping rectangles share their first cut. On 2026-07-24,
  human inspection of `denmark-locations-8a3b86c.pmtiles` in MapLibre
  found no visible seam at z9/285/148 or z9/286/147. That renderer
  comparison is consistent with SVG antialiasing the abutting fills
  independently. A throwaway path sweep informed the original reading.
  The repeatable geometry check is
  `ring_cap_partition_preserves_coverage` (run by `brokkr check`), which
  uses an independent XOR to check for area lost or gained on a
  many-holed fixture. The cut remains a polygon boundary, so a style
  using `fill-outline-color` or drawing a line layer over the ocean
  would show it. Shortbread's ocean is a plain fill.
- **`elivagar verify`**: PASS on both the archive (1,296,998 tiles, 26
  layers) and the artifact (9,177,102 tiles, `--unique-payloads`).
- **Counters**: `ring_cap_partitions` / `ring_cap_pieces` were absent from
  the gate build's sidecar (the drain omits a zero tally), and that is
  correct rather than a wiring fault - an artifact-active extract takes its
  interior tiles from the artifact, so the two denmark offenders were
  partitioned during `ocean-build`, which at the time was not a measured
  command. (It is now the `ocean-build` bench, and drains the same
  end-of-run counters as a run.) (The 20 `*_wait_ns` counters
  in the same run come through the same `counter_group!` macro and the same
  end-of-run flush, which is what rules out the wiring fault.) The spec's
  expectation of "partitions 2" holds only for an artifact-absent run.
- **Comparand lost during the landing**: brokkr's archive retention pruned
  `data/tilegen/denmark-locations-da6995f.pmtiles` - the archive the spec
  pinned as the regress comparand - when the fifth build landed. No verdict
  depended on it (the preflight reads the corpus baseline, and `b4f4390` is
  the output-identical pre-landing build that the ring-count measurements
  above were taken from), but a spec that pins an archive across a landing
  has to account for that retention window.

## i_overlay 9.0.0 fixes ported (2026-09-30, OCEAN_POLICY_VERSION v5, denmark locations)

The dev-dependency oracle moved from i_overlay 8.1.0 to 9.0.0 in a
dependency refresh, and the differential oracle tests failed: upstream had
fixed four defects the in-tree engine still carried. Ported: the fragment
splitter's border lookup (upstream issue 87 - segments ending on a column
border live in the LEFT group, the engine looked in the right one), the
removal of the fragment-rect filter on crossings and collinear overlaps
(it dropped any whose rounded point or overlap start fell in a neighbouring
column), the snap-radius exponent cap (56 for i32, saturating), and
collinear output cleanup deferred until after hole binding (upstream issue
91). Both engine entry points now replace their output buffer instead of
appending, since the binder scans all of it, and the binder's unresolved
parent is a sentinel in release builds too.

Readings, all on bygg:

- **Issue 91 tests, both directions**: with pre-bind simplification
  restored for one throwaway build, the ported repros FIRE - index out of
  bounds indexing `parent_for_child` with `ContourIndex::EMPTY` (the panic
  the issue reported on planet OSM buildings, and a release-build panic too,
  since EMPTY is out of range whatever the fill value), and the hole
  `(-4,3),(-4,4),(-3,2)` bound to the triangle `(-1,0),(-4,1),(-3,0)`
  instead of its 13-vertex container. Both original differential oracle
  tests fail the same way. With the fix they CLEAR.
- **Corpus**: `check` refuses exit 2 on
  `config.ocean.artifact_key.policy_version`, as it must.
- **Regress, pre versus post** (artifact-active, each build against its own
  policy's world artifact): 14 of 1,296,998 tiles differ, all `ocean`, all
  structural, no attribute or feature-count change. Every changed vertex
  sits at x 4146..4224 of a 4096 extent - inside the right-hand tile
  buffer, which fill renderers clip away.
- **Attribution, by computed-ocean A/B**: artifact-served tiles cannot
  answer a code toggle, so every arm ran with the artifact line dropped from
  the tilegen block. All four fixes versus all but the border fix: the same
  14 tiles, identical per-zoom structural counts and displacement
  percentiles. All but the border fix versus the pre-change code: 0 diffs,
  every one of 1,296,995 tiles raw byte-equal. So the border fix is the
  whole output change on denmark and the other three are exactly neutral
  there.
- **Mechanism, and how far it is established**: the border lookup is proven
  by how segments are stored - one ending on a column border lives in the
  left group, and the old code searched the right one. Why it lands on the
  right clip edge is conditional: the grid takes `min_x` from the first
  sorted segment and `max_x` from all of them, not from the clip rect, so it
  holds only when a failing call's envelope is the buffered rect,
  [-128, 4224] in tile coordinates. For that envelope it is exact: the span
  4352 is 17 x 256, and every column power a fragment-sized input can pick
  (1 to 5) divides it, so the right edge is always a border entry, while the
  left edge is group 0, which never is. Fragmentation needs over 16,000
  segments, which is why only the largest ocean pieces reach it.
- **The two outliers**: z9/282/150 dropping from exactly 500 rings to 498 is
  two holes touching the right buffer edge that the corrected split absorbs
  into the outer as notches; it never crosses MapLibre's clamp, which acts
  only above 500. The z10 displacement max of 367 is regress's
  nearest-vertex metric, from (4224,3653) to the nearest opposite-side
  vertex (4207,3287) - vertex sampling, not a 367-unit coastline move.
- **Earcut oracle**: 0 over threshold, 0 misattached, every polygon layer,
  post. Pre ocean also 0/0 - earcut does not see this defect.
- **Ring-cap census**: 0 over cap on every polygon layer.
- **`elivagar verify`**: PASS on the pre archive; the defect produces no
  self-intersection that verify reports.
- **World artifact, v5**: `verify --unique-payloads` PASS (9,177,102
  tiles), earcut 0/0 and ring-cap 0 over cap on 9,175,064 unique payloads.
  Regress against the preserved v4 artifact: 26 of 212,393,397 addressed
  tiles differ, all `ocean`, all structural, z1 through z14. Denmark only
  reads a subset of artifact payloads, so this is the world-scale check.
- **No changed edge reaches a visible tile**: `scripts/validate/overlay-diff.mjs`
  compares the edge multisets of each overlay pair and tests every differing
  edge against the visible square [0, 4096]^2 (Liang-Barsky). Calibrated on
  a synthetic pair - an edge moved inside the square counts 4, a buffer-only
  move counts 0. Across all 26 world tiles and all 14 denmark tiles: 0
  changed edges touch the visible square; every one lies at x 4146..4225.
  That is stronger than vertex position, since an outside vertex can still
  move an edge that crosses into the tile. It covers fill renderers that
  clip at the tile: a wide stroke, a translated layer or a consumer that
  draws the buffer could still show it, and it says nothing about
  rasterization being bit-identical.
- **Artifact provenance**: the v5 world artifact was built from the working
  tree before the landing commit, with production code identical to what
  landed (only tests and documents changed afterwards). Its key - shapefile
  hashes, zoom range, compression level, policy version - validates the
  same either way, and an artifact carries no build provenance block of its
  own, so this line is the record connecting it to the landing.
- **Boundary-line oracle reads the same on both sides**: palindromes and
  spurs at z7..z13 plus one spur per zoom at z0..z6, identical counts and
  offenders before and after. Boundaries are lines and never reach the
  polygon engine. Those counts were investigated separately; see "Line
  merger clip-boundary joins" below.
- **Human visual gate, CLOSED** (2026-09-30): the rotated corpus renders -
  z9/282/150 and z14/9262/4771 added to the hard-tiles manifest for this,
  plus the re-rendered z5/17/9, z9/285/148 and z9/286/147 - adjudicated by
  the human and approved. The canonical renders draw the buffer, which is
  why those three changed at all; the change sits outside the tile frame.

## Line merger clip-boundary joins, and the boundary oracle recalibrated (2026-09-30)

The boundary-line oracle had never exited 0. At its 2026-07-12 calibration
(`88f40af`, norway) it read 0 palindromes and 0 duplicates and six spurs
that were accepted as real geometry; the script exits 1 on any count.
Denmark read 300 palindromes and 660 spurs at `f9d3618`, and norway at
the same commit reproduced its calibration exactly, so nothing had
regressed. What the counts contained, taken apart offender by offender
(`line-probe.mjs`, the pre-assembly sort records, and the new `--census`
retrace-extent histogram):

- **A real producer defect, the only one**: the assemble-time line merger
  joined lines at any shared integer endpoint, including one made by the
  clipper. Two different ways leaving a tile through the same quantized
  boundary point were reversed and spliced into an out-and-back. Three of
  norway's six "real-geometry" spurs were this - z13/4319/2421 (982
  units), z12/2159/1210 and z12/2159/1211 - from two admin-4 ways that
  touch the buffer edge at (1565,4224) and (3275,-128). The merger's
  duplicate guards compare whole sequences and did not see it.
- **Quantization-degenerate real geometry**, the rest: islet rings
  narrower than one extent unit whose two sides round onto the same
  points (every denmark palindrome I probed, 3 to 24 units long), 1-unit
  rounding jogs inside long lines (most spurs, including norway's other
  three), and needle-thin spits that share a single quantized vertex at
  their neck. Stroked, each draws the geometry it came from.

The fix, sparred with codex over three rounds (the first proposal -
deleting retrace apexes after quantization - was wrong: it deletes real
coverage and pinned shared vertices, and the merger can rebuild a
half-emitted palindrome):

- `merge_connected_lines` never continues a chain through a point on the
  buffered tile boundary. Those endpoints stay in the graph as chain
  starts and ends, including at degree two. The boundary is derived from
  `EXTENT` and `BUFFER_FRACTION`, with a compile-time check that the
  buffer is a whole number of units. Position is a conservative proxy:
  an authored endpoint that lands on the boundary also stops joining,
  which splits a sub-line but never loses coverage.
- The merger records a witness - which retained segments each output
  chain concatenates, in which orientation - and in debug builds a
  checker verifies consumption against an independent dedup,
  reconstruction, forbidden continuation and edge conservation, reading
  the decoded output. Conservation alone cannot see the norway defect,
  since a splice keeps every edge; forbidden continuation alone cannot see
  the pre-`88f40af` duplicate-pair spike. Each check is proven to fire on
  the transformation it guards: the norway splice, the historical
  duplicate pair on both merger passes, and a dropped edge. Passing
  controls cover a line touching the boundary at an interior vertex next
  to a piece ending there, and interior joins between boundary-ended
  pieces.
- No emitter change: the degenerate geometry is left as it is.

Readings, bygg, locations variant, fix against the build just before it:

- **Norway**: 222 of 13.9M tiles change, 252 features, every displacement
  0. The three spliced spurs are gone; the oracle reads 0 palindromes and
  3 spurs, all 1-unit jogs.
- **Denmark**: 88 tiles change, 118 features, every displacement 0.
  Boundary oracle counts unchanged - denmark's boundaries layer had no
  splices; the changes are in streets, street labels, ferries, pier and
  water lines, cliff lines in `land`, and a few boundary features, since
  every line layer shares the merger.
- **Coverage**: `overlay-diff.mjs` over every changed feature pair on both
  datasets - 118 and 252 - finds 0 edges present on only one side. Every
  change is a pure split. The tool's line path was calibrated first: a
  moved vertex fires, a pure split reads 0.

The oracle's exit status is now driven by the two duplicate categories
only, which read 0 on correct output of both datasets; palindrome and
spur are advisory counts (`--strict` restores the old behaviour). This
gives up an archive-level spike gate on purpose: as an output shape it
could not separate a fabricated out-and-back from degenerate real
geometry, and the merger defects it existed for are now gated in code.

## H8b hot-partition splitting (2026-07-26, landed on 69e829b)

Assemble splits any sort partition whose source record bytes exceed twice
`ELIVAGAR_ASSEMBLE_SPLIT_TARGET` (64 MiB default at this landing; the
current default is in `resources.rs` and reference/cli.md) into contiguous tile-range
pieces, boundaries at byte quantiles from a header-only pre-scan of the hot
partition's sources, each piece an independent worker job and ordered-writer
slot. Counters: `assemble_split_partitions`, `assemble_split_pieces`.

Motivating evidence (germany locations bench `3f042746`, commit `bc71cf1`,
07-15): `assemble_partition_encoded_max` 296.6 MB - ONE z14-block partition
(the Berlin z7 prefix; the oversize-tile table clusters at z10 x530-551
y340-354) carried 10% of the whole 2.99 GB archive behind a single ordered
slot and one serial merge reader (`assemble_reader_ns` max 3.63s). The
writer waited 12.0s on `assemble_partition_batch` (82% of the 14.6s
assemble phase, 14.5 avg cores) while `assemble_claim_window` wait was
7.7ms and parked HWM 1.25 GB of the 2 GiB budget: workers were never
blocked, they ran out of other partitions while the straggler ground
through one reader. Splitting attacks exactly that residue.

Calibration at the landing (denmark locations, plantasjen, dirty-tree
gate runs on `69e829b`):

- **Bit-identity gate PASSED**: `ELIVAGAR_ASSEMBLE_SPLIT_TARGET=10^15`
  (splits impossible, counters read 0/0) vs `=10^6` (37 partitions split
  into 624 pieces) produced byte-identical archives - `git hash-object`
  `b56b45bb535f5c21e8806e6d61679856e7429b8e` on both. Pieces are extra
  order slots draining in the same global Hilbert order, so encoded
  tiles reach the writer unchanged. Artifact ocean run copies did not:
  each reader clips them to its own tile range, so a piece cut inside a
  copied run turned one `add_run` into two, which past the dedup cap
  stores the payload twice. The ordered writer now folds the copy stream
  into maximal same-payload same-zoom runs before `add_run`
  (`RunCopyCoalescer` in `pipeline/assemble/report.rs`), which makes the
  writer's calls independent of every partition, piece and batch edge.
- Unit gates: piece streams concatenate to the whole-partition stream
  (keys AND payloads) for uncompressed and lz4 chunks, across
  multi-section and single-partition chunk files, with a hot tile band
  forcing uneven quantile cuts; single-tile-range partitions and zero
  targets refuse to split.
- The default-target denmark run splits nothing (0/0 counters at 64 MiB;
  denmark's fattest partition is well under 128 MiB), so the standing
  corpus gate exercises the unsplit path and the forced-target pair
  above is the split path's gate.

Germany structural reading at the landing (`2ff3389b`, commit `38ab368`,
bench 1, CONTENDED host - read wall from this row as weather, not
verdict): splits fired on 27 partitions into 197 pieces, and every
straggler signal moved as designed - `assemble_partition_encoded_max`
296.6 MB -> 23.6 MB (12.6x), max reader time per order slot 3.63s ->
0.32s, `assemble_parked_bytes_hwm` 1.25 GB -> 123 MB (a real RAM-ledger
improvement: workers no longer park a gigabyte behind a straggler).
Total reader thread-time 34.6s -> 37.4s is the +8% piece overhead
(pre-scan, re-open, per-piece heap) the quiet-host run must net against
the tail win. The assemble phase read 22.0 GB from disk vs 10.3 GB
pre-landing: the contended host (half the RAM taken by cross-project
load) could not hold the 14.7 GB of sort chunks in page cache, so the
phase-duration comparison (14.6s -> 16.0s) is void alongside wall.

Wall verdict, priced on a quiet host (bygg, 2026-08-07, commit `4ab14f2`,
germany locations, one iteration each): splitter active `6518faea` and
suppressed with `ELIVAGAR_ASSEMBLE_SPLIT_TARGET=999999999999` `43aa1f09`
both ran 26.8 s. At that scale the splitter is wall-neutral; its payoff is
the bounded straggler and parked-bytes reading above.

Piece planning since 2026-11-29 reads no records: every sort chunk section
carries a bucket directory (exact decoded bytes per bucket of the
partition's fixed 4096-bucket grid, and seek points), the planner cuts on
that, and a compressed piece replays less than one 256 KiB frame instead
of its section prefix. The layout is documented in
`crates/lib/src/sort/format.rs`.

## Planet phase12 way-index faults (2026-11-16, bygg, script bench)

The 2026-11-16 control `b23cccaf` records a 32-thread pipeline budget
and kernel 7.2.14. The 2026-08-07 typed run `4994452d` records kernel
7.1.4.
Planet locations, `brokkr bench --iterations 1 tilegen --dataset planet
--variant locations`, the bench store's first planet rows.

| run | commit | wall | phase12 | p12 cores | p12 majflt |
|---|---|---|---|---|---|
| `b23cccaf` | `ad5b716` | 11:43 | 467 s | 18.8 | 1.56M |
| `938a987b` | `ad5b716` | 11:42 | 469 s | 18.7 | 1.57M |
| `0e9eb87b` | `5e9cd05` (August) | failed at ocean | 436 s | 18.6 | 1.41M |
| `c437bee3` | `273ce43` frame replay | 11:10 | 437 s | 20.0 | 1.40M |
| `0d9cea4e` | `23a8683` index populate | 10:03 | 371 s | 23.9 | 116K |

The August typed run `4994452d` (`5e9cd05`) read 358 s, 22.5 cores, 59K
major faults. The same commit rebuilt on 2026-11-16 faulted 1.41M times
(its run fails at ocean on today's artifact key, after phase12), so most
of the November phase12 loss was the host, not the code. Every fault fell
in the relation tail, about 4.5 KB per fault, while the tail read the
6.2 GB `way_data.bin` plus 0.6 GB sorted offsets back in relation order:
the main pass's sort-chunk writes evict the freshly appended way index
before the tail reads it. Two fixes, both host-independent:

- `273ce43`: the cap-tripped relation buffer (1.9 GB decompressed at
  planet against the 1 GB cap) no longer re-reads the input through
  `BlobFilter::only_relations`, about 85 GB on this file; the tail
  replays the recorded relation frames, 855 MB in one run
  (`relation_replay_bytes`). Phase12 disk read 291 -> 193 GB. It did not
  touch the faults: the re-read was not what evicted the index.
- `23a8683`: `MADV_POPULATE_READ` on both way-index maps at
  `finish_writing`, 2.43 s (`way_index_populate_ns`). Faults 1.40M ->
  116K, phase12 back to 24 busy cores.

The residual 116K faults are later reclaim: the tail itself writes about
26 GB of sort output while it runs.

## Planet assemble and close (2026-11-16, bygg, script bench)

Same host and spelling as the section above; one iteration per row.

| run | commit / arm | wall | phase12 | assemble | assemble peak anon |
|---|---|---|---|---|---|
| `a2dfe2fa` | `3295854` glibc | 9:44 | 358.8 s | 223.5 s | 7.9 GB |
| `6330ddd5` | `3295854` jemalloc preload | 9:40 | 375.8 s | 202.2 s | 4.7 GB |
| `6f1deeae` | `3295854` jemalloc thp:always, metadata_thp:always | 9:40 | 375.1 s | 202.9 s | 4.7 GB |
| `23e3f4a9` | `4c73021` slab batches, glibc | 9:18 | 357.0 s | 199.7 s | 9.2 GB |
| `f5462f22` | `4c73021`, `ELIVAGAR_ASSEMBLE_WORKERS=12` | 9:15 | 357.0 s | 195.8 s | 16.1 GB |

- `3295854` parallel leaf directories: the window from the dedup counters
  to the directory counters fell from 9.1 s (`938a987b`) to 2.8 s.
- Leaf directories compressed during assembly (2026-11-29, plantasjen,
  landed after `3f8607b`): the raw directory-entry spill and its reread
  at close are gone, with identical directory bytes. Not yet measured at
  planet, where the spill was ~1.4 GB and the close window 2.8 s. On
  denmark locations (230,494 entries) the window fell 11.6 -> 9.0 ms and
  `pmtiles_write_wait_ns` 12.1 -> 9.2 ms, with wall unchanged (7628 ms
  `91dc84a9` vs 7647 ms `c6d499eb`, inside noise); the 500K-tile
  pmtiles-writer bench's best writer pass went 143.0 -> 139.5 ms
  (`521d0f36` vs `693d864a`), also inside its run-to-run spread.
- Allocator: wall is par across all three arms, so the system allocator
  stays (`crates/cli/src/main.rs` records the ruling). The arms split by
  phase - jemalloc 21 s faster in assemble, 17 s slower in phase12 with
  2.6x the minor faults - and the THP settings changed nothing on a host
  whose THP is already `always`. The jemalloc arms were tagged by
  `MALLOC_CONF` (captured) and confirmed by `malloc_held_*` reading 0.
- `4c73021` slab batches removed about 2.5 billion per-record payload
  allocations from the assemble read path: assemble minor faults 31M ->
  0.85M, assemble 223.5 -> 199.7 s, under glibc faster than the jemalloc
  arms. Peak anon grows by the recycled slabs (three per worker) and the
  per-source record buffers.
- The brokkr sidecar's `vol_cs` is the main task's count, which during
  assemble is the ordered writer, not the phase: about 1M on every arm,
  so the writer still waits on batches. Twelve merge readers instead of
  eight moved wall by 3 s, so reader count is not what holds assemble at
  ~17.6 of 24 cores.
- Ruled out, huge pages for the node and way stores: a locations build
  has no node store, and after `23a8683` loads the way index sequentially
  nothing in it is slow enough to pay for. Revisit only for a raw-input
  planet build, where the node store does exist.
- Ruled out, slowest-first partition scheduling: the PMTiles writer emits
  tiles in tile-id order, so finishing a slow partition early only parks
  its output until every partition before it lands. The allocation churn
  that showed up as the jemalloc assemble gap was the better target, and
  `4c73021` took it.

## Assemble workers read and encode their own slots (2026-11-29, plantasjen)

`ff214f7` against its parent `8cecd46`, locations, best of 3, clean tree.
Each assemble worker, one per thread, now merges and encodes its slot tile
by tile; the eight serial merge readers with a spawned encoder thread each
and the rayon encode of 32 MiB raw batches are gone.

| dataset | run (parent / landing) | wall | assemble | assemble peak anon |
|---|---|---|---|---|
| denmark | `c713a59b` / `ad93f685` | 6.74 -> 6.68 s | 799 -> 777 ms | 1.73 -> 1.12 GB |
| germany | `835ddc10` / `215d325c` | 49.1 -> 44.0 s | 15.19 -> 11.72 s | 1.53 -> 1.09 GB |

- Germany was reader-bound before: at `8cecd46` the writer waited 11.6 s
  of a 13.7 s assemble on batches while the readers waited 6 ms in total
  on their encoders (`5714e379`). Raising the old shape's worker cap to 24
  also helped (9.35 s, `bec8491e`) but tripped the park budget (2.5 GB
  parked) and raised assemble peak anon from 1.53 to 4.95 GB (peak RSS
  1.59 to 5.01 GB) against the 8-worker `835ddc10`.
- Germany assemble reads its 13 GB of chunks from the device and is
  sensitive to page-cache state: one development build of the new shape
  measured 11.3 and 8.1 s on single back-to-back runs (`cdce2757`,
  `fd752341`). Both arms above read about 13 GB, so
  the pair is comparable; single germany runs are not.
- Denmark is CPU-saturated in assemble on either shape (about 21 of 24
  cores), so its gain is small.
- Output is byte-identical: corpus check passes and raw-exact regress
  against the parent archive finds no differing tile, unsplit and with the
  split target forced to 10^6 bytes.

### Planet assemble memory after the change (bygg, 32 workers)

Observations, not a matched pair: no planet cell exists at `8cecd46` or
`ff214f7`, and the cells below sit well over a hundred commits after the
2026-11-16 planet table above. Locations, default block, one iteration,
clean tree. Peak anon is the sidecar's process-wide peak during the
assemble phase; `SORT_END` is the same reading for the sort phase, the
last before assemble. Peak RSS is the process high-water mark at the end
of assemble. Allocator figures are `malloc_*_assemble_end` snapshots.

| run | commit | assemble | sort-end anon | assemble peak anon | peak RSS | parked HWM | malloc held / live at end |
|---|---|---|---|---|---|---|---|
| `fea81ac9` | `f117beb` | 117.9 s | 7.81 GB | 14.65 GB | 15.4 GB | 2.19 GB | 14.6 GB / 34 MB |
| `8273bfb9` | `66576e7` | 115.2 s | 5.43 GB | 12.31 GB | 13.2 GB | 2.17 GB | 9.6 GB / 34 MB |

- Against the old shape at the same host, `23e3f4a9` (8 workers) peaked at
  9.17 GB and `f5462f22` (12 workers, same commit) at 16.13 GB. Four extra
  old-shape workers coincided with 7 GB more peak, far beyond their
  nominal 384 MiB of slabs, so these process-wide readings do not
  attribute memory to an owner, and none of these rows isolates the
  worker change.
- The park budget charges only encoded batches awaiting or in the ordered
  write; merge read buffers (up to `sort_merge_max_fanin` 299 sources per
  reader at 256 KiB each), worker scratch and allocator retention sit
  outside it, and the charged bytes themselves overshoot (2.17 GB against
  2 GiB).
- A like-for-like planet comparison across the worker change was judged
  unneeded on 2026-12-02: no decision turns on it, and the host fits
  either shape. Let the decision pick the experiment. A worker-cap default
  or a memory target is judged on a same-revision cap sweep (for example
  8 against 32) at the revision being shipped, reading peak RSS and wall
  beside assemble anon. Attributing a planet memory regression to the
  worker redesign takes the matched `8cecd46` / `ff214f7` pair at equal
  cap and split target.

## Spill lanes (2026-12-01, bygg 32 threads, denmark locations)

A coalescer spill stays on the producer that trips the sort budget but
sorts and writes on helper OS threads borrowed for it (`sort/lanes.rs`):
a sample sort scatters records into per-lane key ranges, and plain chunks
are written positionally, one byte-balanced span per lane, byte-identical
to the serial writer.

Before: on denmark every phase12 spill landed after the read. Process
samples of `064303a5` show the read at 31 of 32 cores until about 1.15 s,
13 MB written by 1.2 s, then about one core for 0.4 s writing 0.87 GB, the
0.1 s relation tail, and about one core writing 0.47 GB to the phase end.
A hotpath at the parent (`461ae551`) puts the four chunk writes at 1.35 s,
about half sort and half serialization (`sort_chunk_write` 662 ms).

| run | wall, best of 3 | phase12 | `sort_chunk_write` | peak RSS |
|---|---|---|---|---|
| `064303a5` (parent code, clean) | 3856 ms | 2123 ms | 627 ms | 2.30 GB |
| `c37e598c` (landing diff, dirty tree) | 3103 ms | 1375 ms | 370 ms | 2.36 GB |

- The landing arm ran from the uncommitted diff, so brokkr stores it as
  non-comparable; the 20 percent is far outside the variance the reading
  rules allow for. The 60 MB peak RSS increase is not attributed by
  allocation; the scatter's second descriptor vector (24 bytes per
  record) is the largest new allocation.
- A dedicated spill writer thread was weighed and refused: on denmark it
  could overlap only the relation tail, the residual write at `finish`
  stays serial, and on a CPU-saturated planet read it moves the same write
  CPU to another thread while holding detached GiB buffers. The reasoning
  is at the top of `sort/lanes.rs`.
- Mid-read spills on planet pay their helpers back; see "Spill lanes
  during the planet read" below.

## Spill lanes during the planet read (2026-12-02, bygg 32 threads)

Most planet spills land while the read is still running, so lanes there
compete with way tasks and decoders. `ELIVAGAR_PHASE12_READ_SPILL_LANES=1`
runs every spill that starts before the main source joins on its producer
alone and leaves later spills their helpers. One run per arm, planet
locations, default tilegen block, both arms on the same uncommitted tree
(72c37a7 plus the knob and its counters), default arm first:

| | default (`fb215932`) | read cap 1 (`8bcc42db`) |
|---|---|---|
| wall | 425.2 s | 448.5 s |
| phase12 | 315.3 s | 341.8 s |
| phase12 CPU | 7235 core-s, 23.0 avg cores | 6544 core-s, 19.2 avg cores |
| phase12 peak anon | 6.97 GB | 8.98 GB |
| read spills, helpers wanted / granted / denied spills | 269, 8339 / 8029 / 10 | 269, 0 / 0 / 0 |
| `phase12_spill_read_ns` | 126.7 s | 315.2 s |
| after-read spills, `phase12_spill_after_ns` | 30, 10.06 s | 30, 10.13 s |
| `way_budget_wait_ns` | 78.4 s | 35.9 s |
| assemble | 108.8 s | 105.5 s |

- Taking helpers away during the read saved about 690 core-seconds of
  CPU and cost 26.5 s of phase12 and 2 GB of peak anon memory, since
  serial spills hold their detached GiB buffers longer. A lane cap tied
  to the read state is therefore refused. The pair does not show that
  every intermediate cap loses.
- One pair, run in a fixed order, is evidence from that pair, not a
  measured noise bound. The admission-wait drop in the capped arm is an
  observed difference only; this pair does not say where the dispatcher's
  time went instead.
- `phase12_spill_{read,after}_*` are summed per spill by the read state
  sampled at spill start; `_ns` is elapsed time across overlapping spills,
  not CPU, and `helpers_granted` counts slots, so a helper whose spawn
  failed still counts.

## The sort seam at planet, and why it stays (2026-12-01, bygg 32 threads)

Clean single runs at f117beb, locations input, default tilegen block:
hotpath `8b24406c` on denmark, timing `fea81ac9` on planet.

| | denmark | planet |
|---|---|---|
| wall | 3.79 s (hotpath) | 449 s |
| phase12 / assemble | 1586 / 446 ms | 330 / 118 s |
| `sort_records` / `sort_record_bytes` | 16.0 M / 1.36 GB | 2.64 G / 258 GB |
| `sort_merge_bytes`, chunks, max fan-in | 1.55 GB, 4, 3 | 290 GB, 299, 299 |
| `sort_chunk_write` (summed) | 483 ms | 116.8 s |
| `assemble_reader_total` (summed, 32 workers) | 1.41 s | 561 s |
| peak RSS | 5.2 GB (hotpath) | 15.4 GB |

- Denmark: `write_spill` is 4 calls, 624 ms caller-side including the
  descriptor sort, against `process_way_into` 31.5 s and
  `emit_polygon_feature` 22.3 s summed. The device wrote nothing; the
  chunks never leave the page cache.
- Planet phase12 runs at about 30 of 32 cores (`utime` samples) from 60 s
  to its end, and `read_decoded_send` waits 2337 s summed: the read is
  CPU-bound downstream. Spill writing alone (`sort_chunk_write`, which
  opens after the sort) is about 1.4 percent of its core-seconds. What
  the helper lanes add is priced in "Spill lanes during the planet read".
- Planet assemble runs at about 24 cores user plus 1 system while the
  device reads 294 GB in the phase window against 290 GB of
  `sort_merge_bytes`, and writes 66 GB against 67 GB of output: each
  chunk byte is read about once, with no fragmentation over-fetch.

Refused on these numbers, both in full and as a bucket store alone:
replacing sorted runs and the k-way merge with tile-prefix buckets, and
emitting spatial feature packets whose tiles are expanded in assembly.
Planet's sort data is eight times RAM, so any store still writes and reads
back essentially every byte, and today's layout already reads each byte
once. A counting scatter removes cross-tile comparisons but keeps the
scatter, the serialization and the write, and per-tile ordering still
merges records from every spill. Packets move pyramid descent into
assembly rather than removing it, and geometry, not record serialization,
is where both phases spend CPU. Reopen the bucket store only if refill
stalls in the merge survive read-ahead on the current layout; reopen
packets only on a measured net byte saving at planet, or on a host whose
scratch capacity or bandwidth is the limit. The idle cores in planet
assemble are read-side, not a storage-shape question: see the next section.

## Where planet assemble waits (2026-12-01, bygg 32 threads, planet locations)

Single runs on the tree after ebc8732, dirty, default tilegen block. Two
instruments were added first. `assemble_reader_total` now also counts each
slot's reader setup (opening every source, compressed-prefix replay,
priming the merge), which the earlier span missed and which, for most of
the 127293 order slots, is where their whole extent is read.
`sort_merge_read_wait_ns` sums the elapsed time inside every synchronous
file call beneath the merge readers' buffers: open, magic check, seek and
each underlying read, with kernel work, page-cache copies, device stalls
and descheduling inside those calls.

| run | assemble | `assemble_reader_total` | `sort_merge_read_wait` |
|---|---|---|---|
| `fea81ac9` (f117beb, setup uncounted) | 117.9 s | 561 s | - |
| `66df9ebe` | 109.7 s | 1320 s | 954 s |
| `598a69f1`, WILLNEED on every extent | 104.0 s | 1071 s | 676 s |
| `7b3437a7`, WILLNEED on every extent | 109.0 s | - | 903 s |

- Hot-partition piece planning used to read every source's bucket
  directory serially on the main thread before any worker started: 6.3 s
  at about one tenth of a core. Planned on the worker count of threads it
  takes 1.7 s (`66df9ebe`), with identical plans.
- Of 1320 summed reader-seconds, 954 are inside file calls. The other
  366 s, about 11 s per worker of a 110 s phase, is an upper bound on
  decode, validation, heap work and the slab copy together; a cheaper
  merge loop (loser tree, cached comparison prefixes, winner-run draining)
  can recover only part of it. Claim-window waits are 0.026 s summed.
- `POSIX_FADV_WILLNEED` over each reader's extent at open was inconclusive
  in two runs: one moved read wait and assemble down, the other matched
  the unhinted run. It was not kept. The merge pulls about 2.8 GB/s from
  the device, alongside the output writes.

Shared chunk handles (2026-12-02, same host and block, clean 66576e7
against its dirty shared-handle tree). Each merge source used to open its chunk, read the magic and
seek, once per slot: up to fan-in times workers descriptors, about 9,600
at planet. Each chunk is now opened once when the store is indexed and
read positionally by every directory and merge reader, so the descriptor
count is the chunk count. `sort_merge_read_wait_ns` lost the open, magic
read and seek with it, so its values across this change do not compare.

| run | assemble | `assemble_reader_total` | `sort_merge_read_wait` | device reads |
|---|---|---|---|---|
| `8273bfb9` (66576e7, per-slot opens) | 115.2 s | 1571 s | 1210 s | 293 GB |
| `119e158f` (shared handles, dirty) | 108.2 s | 1343 s | 993 s | 295 GB |

Assemble CPU was equal (247 against 248 thousand jiffies), as were tiles,
features and tile bytes. One pair, 6.1% faster, inside the 104 to 118 s
spread of the earlier cells: the kernel now keeps one readahead state per
chunk shared by its readers instead of a fresh one per reader and slot,
and these totals cannot show whether refills on the slots that govern
completion got slower or faster.

Open: whether the slots that govern completion are delayed by request
latency, by aggregate device bandwidth, or by their own serial work. A
bounded lookahead at a fixed worker count, prioritising the slots the
writer waits on, shows whether moving reads earlier shortens the
writer's wait for its next slot and assemble wall, though it also moves
I/O concurrency and cache residency; compressed chunks, at their phase12 and
decode cost, are the direct lever on the second. Running more workers
than threads changes too much at once to separate the two.

## The ordered writer is off the critical path (2026-12-02, bygg 32 threads, planet locations)

One thread drains assemble output in Hilbert order: it dedups each
payload (one XXH3-128 pass, then a byte comparison against the write
buffer or a positional read-back before any reuse), assigns offsets and
writes. Two designs to take work off it were refused here.

`assemble_writer_tail_ns` is the instrument added for the question the
stall counters cannot answer: wall time from the latest assemble worker's
exit from its claim loop to the end of the ordered drain, final coalesced
run included, `write_to` timed separately. Once every slot is claimed the
park budget throttles nothing, so a writer that lagged its producers at the
end of the phase would not show in the claim-window wait.

| run | assemble | writer tail | `assemble_partition_batch` wait | claim-window wait, summed |
|---|---|---|---|---|
| `66df9ebe` (ebc8732, dirty) | 109.7 s | - | 62.6 s | 0.025 s |
| `a5dd9362` (e6c569c plus the counter, dirty) | 113.2 s | 0.13 s | 62.6 s | 0.011 s |

The writer is blocked in `recv` for more than half the phase, workers
almost never wait on it, and it finishes 0.13 s after the last worker
timestamps its claim-loop exit. `pmtiles_write` (the final `write_to`) is 0.31 s.

- Planner plus positional I/O workers (offsets assigned in order, payloads
  written out of order, as pbfhogg's parallel writer does): refused. With
  claim backpressure near zero, the exposed tail is the writer time it
  could plainly remove. It would also have to retain candidate bytes, or
  wait for the earlier write to land, before the dedup byte comparison,
  which today checks the write buffer or reads earlier output back from the
  file. Reopen on a material writer tail
  or claim-window wait attributable to payload I/O, or on output writes
  shown to slow the merge reads.
- A bounded cache of final uncompressed tile bytes in front of
  compression, which would let a repeated computed tile skip compression
  without touching placement: refused as unpriced. The planet dedup count
  (218M reused of 270M addressed tiles) mixes in artifact run copies, which
  arrive compressed and never reach the compressor, so it says nothing
  about the hit rate among computed tiles, and nothing else measures that
  rate. Reopen on evidence
  of expensive, nearby computed duplicates in the slots that delay
  publication.

## Ring role typing (2026-11-27, plantasjen, denmark locations)

Three iterations per run. Timing and peak sampled RSS come from the fastest
timing iteration. The allocation columns are whole-function-report totals
from separate runs in byte and count mode. Scratch was under the writable
target directory on the same NVMe drive. The implementation runs use
uncommitted snapshots identified by their Brokkr run IDs.

| source | timing run | wall ms | peak RSS KiB | byte run | bytes | count run | allocations |
|---|---|---:|---:|---|---:|---|---:|
| `79a22cab0` baseline | `4b7c9569` | 11741.081 | 2098528 | `6d09932a` | 24.5 GB | `b45843c1` | 135882055 |
| `79a22cab0` baseline repeat | `63e09f13` | 11617.105 | 2174744 | | | | |
| Draft producers and editors | `04d8eec2` | 11310.002 | 2081208 | `e433ca3b` | 24.5 GB | `c1ae83ca` | 136652472 |
| Typed descent and encoding | `89affe6b` | 11198.226 | 2068292 | `c4c7ed85` | 24.5 GB | `bc2f685d` | 136650600 |
| Typed extraction and sweep | `9bf3070f` | 11152.091 | 2103636 | `41c7f62d` | 24.5 GB | `cf476daa` | 136650898 |
| `394cbf3` landed, clean tree | `f3b6804c` | 11903.484 | 2182396 | `47dc19a4` | 24.8 GB | `3404f6d6` | 136651436 |

The first draft timing run `f0a671ee` peaked at 2266260 KiB (8.0% above
the first baseline). The first descent timing run `33e39b33` peaked at
2235128 KiB (6.5% above). Both repeats fell within the 5% limit against
both baseline runs. The landed row is the whole change measured as one
commit under the unmodified host config; against the first baseline it
is 1.4% slower, 4.0% higher in peak RSS, 1.2% higher in allocated bytes
and 0.6% higher in allocation count, each inside the 5% limit. The
first baseline exercised the ocean union with
430 inputs and recorded no ring-cap partitions.

Timing artifact hashes are `eb6e16533a99ac3298fb1ea0bdec8286` for the
draft stage, `d2759bfa2ba9b68b627f7eaed222a8d6` for typed descent, and
`4084af78db14623d4b6ca6b9970fa84e` for typed extraction.

## Coordinate space typing (2026-11-27, plantasjen)

Denmark locations with the default, artifact-active tilegen block. Wall time
and sampled peak RSS are from the fastest of three iterations. The integer
change was measured as an uncommitted worktree based on `394cbf3`. The
baseline repeat and integer run used the same writable scratch directory.

| source | timing run | wall ms | peak RSS KiB |
|---|---|---:|---:|
| `394cbf3` baseline | `f3b6804c` | 11903.484 | 2182396 |
| `394cbf3` repeat | `5682642d` | 11116.380 | 2221488 |
| Integer coordinate spaces | `6d6a619e` | 11358.086 | 2273504 |

The integer run was 4.6% faster than the original baseline and 2.2% slower
than the repeat. Peak RSS rose 4.2% and 2.3%, respectively. Both metrics
are within the 5% bound against both baselines.

The allocation-count run `44a3adf9` recorded 136,673,946 allocations with
`HOTPATH_ALLOC_METRIC=count`, up 0.016% from `394cbf3` run `3404f6d6`
(136,651,436 allocations) and within the 1% bound. The byte-mode run
`0152271e` allocated 24.5 GB, compared with 24.8 GB in baseline run
`47dc19a4`.

The world ocean build took 5m28s at `394cbf3` (Brokkr history 99475)
and 5m21s with the integer change (99487). These are single builds with
the same two shapefiles. Raw comparison found identical stored payloads
at all 212,393,398 tile addresses.

## Relation assembly (plantasjen, locations)

The pre-rewrite baseline is `7bc117d71` on plantasjen, with the locations
inputs, the default tilegen block and three iterations per run. These runs
used a writable workspace scratch directory because the mounted input data
was read-only in the session.

| Dataset | Run UUID | Best of 3 | Relation tail (ns) |
|---|---|---:|---:|
| Denmark | `13b35c40ba774223a19ea63cc3d9ced5` | 11.829 s | 224,436,300 |
| Denmark | `3b132d5af5434921bed0f44187e027bb` | 11.051 s | 222,883,148 |
| Norway | `a31e66d57d2a458084b4c5f871b038f6` | 31.579 s | 14,251,589,249 |
| Norway | `d3b5721ef5a0462fbfa5a0771561ba2f` | 32.159 s | 14,343,050,846 |

The run spread is 0.779 s for Denmark and 0.580 s for Norway.

The first uncommitted rewrite measured 11.5 s in Denmark
(`cde28b4af61f4be2b4941e339a479e47`) and 45.9 s in Norway
(`d6fd2c66d52f4909b993e328cca5d1d8`). Norway's relation tail rose from
14.25 s to 29.21 s, while way-index coordinate data grew from 419,529,268
to 454,852,266 bytes for 3,533,010 indexed ways. The hotpath run
`c107510ea363412a9adcb51463021f6c` attributed 361.78 s of aggregate worker
time to 1,144,397 Difference calls. A bbox containment certificate skips
the per-candidate call when no host boundary meets the inner bbox and the
bbox lies wholly in or out of the host. Ambiguous candidates still use
Difference. These working-tree measurements are marked dirty by Brokkr.

The first containment shortcut reduced the Norway run to 37.2 s
(`277effdf280d4b418585b1808e643fcb`) and the relation tail to 19.42 s.
That result remained above the 5% limit.

Indexing large host boundaries and testing exact segment entry into the
inner's open bbox reduced the remaining Norway Difference calls to
301,861 in the phase12 profile `0609d034bfce43248ef43d713cf525ae`.
The next best-of-three run `4f4b564648b04a448cc5b6f2ca7e6243` took
33.079 s, with a 17.24 s relation tail. The 4.75% increase over the
fastest original baseline triggered the repeat rule.

The Denmark repeat was 11.160 s at the baseline
(`1250ef2d1eb1481e85ce6f92bf44ff10`) and 11.183 s with indexed containment
(`202486cd14f5404588f2f30fb69b2601`). The Norway repeat was 31.102 s at
the baseline (`4ee90923d0df43eab29e6345998384aa`) and 34.553 s with indexed
containment (`0745c1ddb209430cb7cedeecc1cc6d34`). That Norway repeat
exceeded the limit even though the first indexed run was within it.

The uncommitted endpoint-ref and E7 lift stage measured 29.910 s in
Norway (`d245f3fc231d4e7b933186bddfdfb3a6`). Its coordinate file was
35,322,998 bytes larger than the baseline, about 10 bytes per indexed way.
Phase12 process writes in the winning iterations were 5,455,652 kB at that
stage and 5,421,200 kB at the baseline. Their reads used different cache
states, so the read totals do not isolate the ref encoding cost.

The final code also certifies separation from the actual edges of short
inner shells when the bbox alone is inconclusive. Difference can compose
strictly isolated holes directly. Debug builds compare both certificates
against the full overlay.

| Dataset | Baseline | Candidate | Wall-time change |
|---|---|---|---:|
| Denmark | 11.160 s, `1250ef2d1eb1481e85ce6f92bf44ff10` | 11.081 s, `ab96307aaf5641de996e3b3f681873f9` | -0.71% |
| Norway repeat | 30.270 s, `bfeefbb9c9104d5a9476a9e5a46f07e6` | 31.735 s, `5d7cce64d52644a899ef1ec1cded84b1` | +4.84% |

The Norway repeat's relation tail was 14.41 s at the baseline and 15.83 s
with the rewrite. The preceding 33.233 s run
(`0f1a06dfa7c14bca9a9d10e342c6a9b0`) triggered the repeat. The final
candidate timings were measured on the uncommitted working tree and
compared numerically because Brokkr excludes dirty runs from commit
comparisons.

The final Denmark archive preserved the indexed candidate's tile bytes.
In Norway, the isolated-hole shortcut changed one forest ring's starting
vertex at z14/8608/4632. Every contour in the tile retained its vertex
cycle, winding, and attributes.

### Hole cuts after the shortcut

Later work certifies long inner shells too, and widened the direct cut.
A hole skips the overlay when its host certified it clear of the
shell, it has no holes of its own, and its contour touches and nests in
no other hole. Comparing actual edges, not bboxes, settles that last
condition. When every hole qualifies, the holes are spliced directly.
When only some do, Difference cuts the rest first. Each deferred hole
is then certified against the rounded remainder before it is spliced:
no remainder edge may touch it, no remainder contour may lie inside it,
and exactly one component's fill must hold it. If any hole fails, the
whole cut falls back to a single Difference over every hole. The
certificate is checked on the rounded output because rounding a
touching hole's crossings with the shell can move a surviving shell
edge onto a hole that was clear in the input. The input separation
check keeps contacts that the exact input already has. Debug builds
compare every splice with Difference on the same subject.

On bygg, Norway locations hotpath runs, `difference_into` took 7.29 s
over 32524 calls at c130906 (`1fd4ceef60bd492691e42fc18410fd99`). With
the mixed route it took 3.63 s over the same calls
(`462fea78c8ab422f99106b58d75637a6`, dirty tree). `assemble` fell from
43.5 s to 42.1 s of thread time, so the certificates spend about 2.3 s
of the saving. Denmark locations output was unchanged.

## Integer line pipeline (plantasjen, locations)

Denmark locations, default artifact-active tilegen block, measured child
wall time from the best of three iterations. The candidate runs used a
writable scratch directory on the same NVMe device as the baseline. Brokkr
records both candidates as dirty worktrees based on `ff069027`; the run IDs
and executable hashes identify the exact measurements.

| Source | Run | Executable hash | Best wall ms |
|---|---|---|---:|
| `782d47c` baseline | `9390983a` | `0b5babf0061f5ed03d194906610163d6` | 11131.936 |
| Integer points and way polygon zoom starts | `56590aec` | `a7a107aca4c67dad05d104c538c1c994` | 11263.531 |
| Integer lines | `3f868f6b` | `95fb3b1fb3ddb83d164d380625facf20` | 11472.261 |

The first point-stage run (`b14a562d`) took 11839.664 ms. Its
post-assembly interval was 590 ms longer than the baseline's. The repeat
used the same executable. Its best time was 1.18% above the baseline, and
the full integer line pipeline was 3.06% above it. Both are within the 5%
limit.

The profiled run `e598d84a` used executable
`78e9c4542b2ec0d292b10b1b3a3cf39e` and took 12405.983 ms. Its profile
recorded 2,033,002 calls to `emit_line_feature` at 1.78 microseconds per
call, totaling 3.61 s across workers.

## Typed tile-local geometry baseline (2026-11-28, plantasjen)

Denmark locations, three iterations per run. The timing run at
`400adf350` (`cac9f163`) logged 11108.366 ms and a peak sampled
RSS of 2130252 KiB. The allocation run at the same commit
(`afbf1e2ea3d2443ea7e00b1f63663891`) took 12465.323 ms and
logged 73.0 GB of process-wide allocation, with peak sampled RSS
7517636 KiB and 1737 ms in assemble. The allocation run used writable
workspace scratch because the usual data mount was read-only in the
sandbox.

The uncommitted polygon policy change took 10999.217 ms in timing run
`0a917f3e5db54cc8a30cea0c7f5bff88`, with a 2085192 KiB high-water
mark and 1669 ms in assemble. The baseline timing high-water mark was
2179440 KiB. Allocation run `d1b705e1c2cc45499f3b67e904610231`
logged 72.8 GB process-wide. Both runs used workspace scratch and are
identified by Brokkr run ID because the implementation was left
uncommitted.

The typed handoff kept Denmark and world-ocean tile payloads byte-identical.
The first timing run (`b3668300`) took 10927.487 ms with a 2266600 KiB
peak, 8.7% above the first polygon-policy measurement. The timing
repeat (`aeb16eae`) took 11046.961 ms with a 2234300 KiB peak and 1620 ms
in assemble. A fresh policy-only control (`6a8124b2`) using the same
rebuilt v10 ocean artifact and scratch configuration took 10974.169 ms
with a 2214932 KiB peak. Against that control the handoff repeat was
0.7% slower and 0.9% higher in peak RSS, and against `400adf350` it
was 0.6% faster and 2.5% higher in peak RSS. Allocation run `13f6faa4`
logged 72.9 GB process-wide. The world-ocean rebuild used the CLI's
explicit scratch path and took 5m27s.

Order-independent line merging took 11104.447 ms with a 2120740 KiB peak
and 1642 ms in assemble (`c5fec40a`). Allocation run `4c8cd6cc`
logged 73.0 GB process-wide. Denmark had 5812 raw payload differences
and 1093 changed corpus leaf runs, all confined to lines below z14.
The semantic regress report had zero moves and zero additions or
removals. The edge oracle agreed across all 1326396 tiles, and the
boundary oracle found no duplicate categories. The five tiles reviewed
by changed feature count were 13/4380/2564, 13/4303/2561, 13/4311/2571,
13/4382/2563 and 13/4328/2544.

The typed sort payload took 11157.814 ms with a 2164344 KiB peak and
1698 ms in assemble (`f2b7772d`). The sort marker covered 645 us,
compared with 676 us for the line-merger run. The same run recorded
1355774817 sort-record bytes and zero
`assemble_equal_id_cross_group_ties`. Allocation run `a11f72e9`
logged 74.3 GB process-wide, with a 7041652 KiB peak. These runs used
the v11 ocean artifact in workspace scratch and are identified by
Brokkr run ID because the implementation was left uncommitted.

The v11 artifact changed the order of equal-ID features in 59242
addressed world-ocean tiles. Semantic regression found zero geometry
moves, structural changes or attribute changes across all 212393398
tiles. Denmark locations had 13339 reordered tile payloads and zero
semantic differences. The corpus check returned the v11 ocean-policy
contract mismatch before hashing features.
The MapLibre review rendered Theisvej and Stjerneparken, with identical
Denmark land-fill screenshots at the two selected zooms. The three
artifact-active Norway coast views showed no seams or wedges.

Borrowed assembly took 10808.019 ms with a 2148440 KiB peak in timing
run `155cf4e7`. Assemble took 1476 ms, down from 1642 ms with the
order-independent line merger and 1698 ms with the typed payload and
owned assembly. The two encoders now share borrowed source views and
the MVT writer sizes messages before writing them into the tile buffer.
Allocation run `a491a975` logged 69.4 GB process-wide, with a
6948928 KiB peak and a total wall time of 11729.760 ms. The borrowed
encoders' stored MVT payloads matched the typed-payload control exactly
for Denmark and the world-ocean artifact.

The archive gates were repeated on a clean build of the landing, the
build recorded in `corpus/denmark/contract.json`. The rebuilt v11 world-ocean artifact
matched the uncommitted v11 build byte for byte, and against the
retained v10 artifact it repeated the reading above: 59242 reordered
tiles, zero semantic differences across all 212393398 tiles. The Denmark
locations build matched the final uncommitted build byte for byte. Against
the parent build at `400adf350` semantic regression found zero
differences in 1326396 tiles, with 16686 payload pairs equal only after
canonical ordering and 1093 settled in the detail pass. The edge oracle
found zero differing line edge groups, verify passed, and the earcut,
ring-cap and boundary-line gates all counted zero. The corpus rotation
changed 1093 leaf runs, all at z5 to z13, and left z0 to z4 and z14
untouched. The ring-grouping oracle and the corpus `rings` dump, both in
tile ID order, were byte-equal over 1767807 polygon feature records.

## Rect-cut routes and the snap certificate (2026-11-28, plantasjen)

The per-pass snap certificate of `4f4a038` was priced against its parent
`6a78e88`, the only change between them. Denmark ran the `locations`
variant under the `computed` tilegen block (both shapefiles, no artifact),
because the parent's ocean policy v12 refuses the active v13 artifact and
the computed block puts every ocean cut on the clipper.

| Run | Commit | Mode | Result |
|---|---|---|---|
| `70a6788b` | `6a78e88` | timing, best of 3 | 14897 ms |
| `de7786ea` | `4f4a038` | timing, best of 3 | 20.3 s |
| `ca7c7a9b` | `e91d83c` | timing, best of 3 | 20.5 s |
| `bfd35b03` | `e91d83c` plus the route counters, dirty | timing, best of 3 | 20.3 s |
| `038c2dcf` | `6a78e88` | hotpath, 1 run | 15493 ms |
| `267242d3` | route counters, dirty | hotpath, 1 run | 20763 ms |
| `cc92c2c2` | `6a78e88` | world ocean-build, 1 run | 5m03s |
| `f46cee0a` | `4f4a038` | world ocean-build, 1 run | 5m04s |
| `e5aedb06` | route counters, dirty | world ocean-build, 1 run | 5m09s |

On denmark the certificate costs 5.4 s, 36 percent of the parent's wall.
The sidecar puts 5.2 s of it in the OCEAN phase (7922 to 13074 ms, CPU
jiffies 9762 to 16225, `--compare 70a6788b de7786ea`); the other phases
are flat. The exact boolean `intersect_rect_into` rose from 19,840 calls
and 53.0 thread-s to 65,168 calls and 114.9 thread-s, and is now the
largest hotpath entry. Increased boolean work is the leading explanation;
the direct cost of the certificate check itself is not isolated, and the
certificate also changes the fragments later cuts receive. The world
ocean-build is flat within single-run variance.

Route counters of the counter tree, one per shape visit (`bfd35b03`,
`e5aedb06`):

| Producer | skip | identity | fast | refused_chain | refused_snap | refused_split_holes |
|---|---|---|---|---|---|---|
| denmark OSM | 9,323,922 | 2,889,448 | 850,914 | 3,412 | 11,023 | 1,385 |
| denmark ocean | 252,934 | 8,630 | 291,082 | 2,180 | 42,217 | 4,905 |
| world ocean | 12,435,477 | 189,722 | 31,429,343 | 13,058 | 314,748 | 42,300 |

The certificate refuses 12.4 percent of the real denmark ocean cuts and
1.0 percent of the world's. Snap refusals describe routing; they are not a
one-for-one count of the extra boolean calls. The counters themselves cost
nothing visible: the counter tree's 20.3 s matches its base `e91d83c` at
20.5 s. The world build also reported `ring_cap_partitions` 3 and
`ring_cap_pieces` 13, the first ocean-build sidecar to carry them.

### Pricing and narrowing the certificate (policy v14, plantasjen)

All rows are denmark `locations`, best of 3. Runs at `ec9d749` with the
working-tree edit named, so dirty (stored, never compared):

| Run | Block | Tree | Result | OCEAN phase |
|---|---|---|---|---|
| `8cedc549` | default | `ec9d749` clean | 8.5 s | 2315 ms |
| `75e7d0a8` | default | certificate skipped | 8.0 s | |
| `5ed37f38` | default | certificate run, result ignored | 8.0 s | 1786 ms |
| `90248c7c` | computed | certificate run, result ignored | 15.9 s | |
| `0c5ea39b` | computed | v14 certificate | 15.7 s | |
| `97390c02` | default | v14 certificate, v13 artifact | 8.0 s | |

The check itself is free; its cost was the booleans it ordered: 0.5 s
(6 percent) of the artifact-active run, all in the boundary band, and
about 4.4 s of the computed one. Instrumenting the refusing clause on the
computed run put about 97 percent of the refusals on one case: a hole cut
by the line, whose rounded crossings sit on the outer's bridge along the
same line. v14 records each rounding's side, shrinks the sweep base to the
one-sided half unit (doubled coordinates), and exempts an on-line segment
covering the whole base. The narrower base alone moved ocean snap
refusals only from 42,217 to 41,963; with the exemption they fall to 846
(OSM 11,023 to 175) on the computed run and from 254 to 4 on the
artifact-active band. `refused_split_holes` rises (ocean 4,905 to
10,752) because passes now get further. The world artifact build was not
re-timed in this pass; the v14 world cells came later (plantasjen hotpath
`436adaac`, bygg `782a9cf4` and `f1f3076b`).

### Split holes on the fast path (policy v15, 2026-12-02, bygg)

Under v14 a fast cut that split the outer while any hole survived went to
the boolean: 10,752 of 14,694 ocean refusals on computed denmark and
72,410 of 105,949 on the world build. v15 attaches each such hole
to one outer when separation is checked exactly: the hole's trace meets
no other outer's trace, and the signed winding of the hole around every
other outer, and of every other outer around the hole, is zero. A hole
whose box meets exactly one outer's box, which holds it, passes on boxes
alone; the rest take the exact tests.

| Run | Block | Tree | Result | Ocean split-hole refusals |
|---|---|---|---|---|
| `7514c78b` | shapefiles (computed) | `813e017` clean | 6.5 s | 10,752 |
| `6887e18f` | shapefiles | per-hole scans, no boxes | 12.5 s | 0 |
| `ab7dc3a6` | shapefiles | box culling | 7.6 s | 0 |
| `88cdb7dc` | shapefiles | box fast-accept (landed) | 5.2 s | 0 |
| `f820775d` | shapefiles | box fast-accept only, rest refused | 5.3 s | 1,093 |
| `d463ed2d` | world ocean-build | landed, 1 iteration | 73.8 s | 0 |

The decision itself is where the cost hides: ocean shapes carry thousands
of island holes, and testing each against whole outers by point and
winding scans is quadratic and cost more than the boolean it replaced. The
world ocean phase went from 21.1 s (`f1f3076b`, v14, dirty) to 16.9 s.
Dirty cells, no clean A/B.

## Pruned artifact directory load (2026-11-29, plantasjen, denmark locations)

An artifact-active run used to flatten and sort the whole world artifact
directory before assembly. It now reads only the leaves routing ids the
extract takes from the artifact (and those routing past z14), keeping
195,021 runs, and the assembly schedule falls from 90,319 partitions to
892, since the dropped artifact-only partitions emitted nothing. Tiles are
byte-identical (`regress --raw-exact`: 0 differing, 0 missing).

| run | commit | wall (best of 3) | SORT_END to ASSEMBLE_START | live heap at assemble start |
|---|---|---|---|---|
| `5af38a3e` | e43c10f (before) | 7596 ms | 338 ms | 582 MB (from `c6d499eb`, same code) |
| `659ba882` | the landing (after) | 7224 ms | 13 ms | 54 MB |

Assembly itself also dropped 1403 ms to 1343 ms.
