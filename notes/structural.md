# Structural

Shape and placement findings from the 2026-10-28 design hunt: axes that
should be types, and the moves, splits and rewrites, each with the payoff a
hunter claimed for it. Type proposals that owned a duplicated decision lived
with that decision in the consolidations file, now drained and deleted.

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

# Tests and documentation

## STR-035 - Test layouts mirror history and module privacy, not the design

- `geometry_tests.rs` (loaded via `#[path]`) covers the float side;
  `bounds_boolean_skipped_when_bbox_contained` asserts an ocean property
  (`push_quantized_pieces` in ocean/emit.rs) from inside the polygon engine's
  tests. Proposed: tests per module named by property.
- `shortbread_tests.rs` (`#[path]` from `shortbread/mod.rs`) still mixes ad
  hoc cases, the now-strict spec harness and a dated "2026-03-03 audit" block
  (B1-B7); per-layer tests beside the layer table would read better.

Reported by every hunt.

## A spill write failing on its final flush is untested

Filed by the spar orchestrator from the spill-lanes landing report. The
spill path now sorts and writes on helper lanes (`sort/lanes.rs`). A write
that fails on its final flush must surface the error from `finish` and
publish no chunk; the spar partner asked for a test of it, and none was
written because no fault-injection hook exists to drive a failing flush.

## The website performance draft still describes a mimalloc allocator

Filed by the spar accountant from the scratch-pool scout. The draft
`notes/website-performance.md`, section on memory, says "The `mimalloc`
global allocator replaces the system allocator" and describes per-worker
scratch pools through `rayon::ThreadLocal` and `map_init`. mimalloc was
removed on 2026-07-15 (system allocator by measurement, recorded in the
header of `crates/cli/src/main.rs` and in AGENTS.md "Conventions"), and the
ocean worker scratch is now owned by its pass, not a thread-local. The
draft must not reach the site in this form.

## The roadmap says instrumented builds OOM at germany scale on this host

Filed by the spar accountant from the world ocean-build hotpath scout.
`notes/planet-30gb-roadmap.md`, "Measurement discipline for NA-and-larger
inputs", says hotpath and alloc builds "OOM at germany scale and above on
this host", and later recommends `perf record` for anything bigger than
norway for the same reason. The text predates the current hosts and does
not say which host it means. Counter-evidence: `reference/performance.md`
"Reference profiles" lists a completed germany hotpath cell, and world
ocean-build hotpath cells completed on plantasjen (`436adaac`) and bygg
(`40e46166`). The claim needs a host and date or removal.

## A world ocean-build peak RSS figure is quoted as 12.7 GB

Filed by the spar accountant from the world ocean-build hotpath scout.
`reference/performance.md`, section on ocean full fills as spans, gives
"peak RSS 12.7 to 8.1 GB (`be785542`, `f0fea55a`)". The sidecar phase
peaks of `be785542` are 12,637,456 kB in ocean and 10,317,444 kB in
assemble, so 12.6 GB; 12.7 GB is the ocean peak of the probe cell
`d463ed2d` (12,693,524 kB). The figure or the cited cell should be
corrected.

---

# Follow-ups from relation assembly

- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
