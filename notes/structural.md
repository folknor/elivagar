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

## No test builds a multi-threaded ocean artifact twice and compares

Filed by the spar accountant from the ocean-corpus scout's report.
AGENTS.md states two builds of one commit are byte-identical on any host,
and the ocean path leans on it: the corpus contract identifies the artifact
by key alone. The only ocean build test,
`synthetic_ocean_archive_matches_policy_golden`, runs one thread on a
fixture its own header says exercises neither snapping nor full fills.
Thread-count independence of `ocean_build` (parallel descent accumulators
flushing in scheduling order, then the sort) is asserted only by comments
in `ocean/emit.rs` and was verified by hand once, by comparing a bygg and a
plantasjen world artifact by xxh128. A small multi-threaded fixture built
at two thread counts and compared byte for byte would pin it.

## A spill write failing on its final flush is untested

Filed by the spar orchestrator from the spill-lanes landing report. The
spill path now sorts and writes on helper lanes (`sort/lanes.rs`). A write
that fails on its final flush must surface the error from `finish` and
publish no chunk; the spar partner asked for a test of it, and none was
written because no fault-injection hook exists to drive a failing flush.

## Two notes documents describe phase12 shapes that no longer exist

Filed by the spar accountant from the relation-plan and node-store scouts'
reports. `notes/website-architecture.md` "Way index" describes 12-byte
entries carrying a count and packed E7 pairs, and relation batches of 1024
resolved on the main thread; the index now stores zigzag endpoint refs and
delta varints behind an externally sorted offset file, and relations
resolve on Rayon workers. `notes/planet-30gb-roadmap.md` H1 says the raw
path stays on pbfhogg's ordered reader for the sorted node store; raw input
now reads through elivagar's own ordered block source and builds the store
on a worker pool. Either correct both or retire the sections.

## reference/performance.md does not describe the host most cells run on

Filed by the spar accountant from the spill-lanes scout's report. The
"Hosts" section lists plantasjen and dm6 only, yet the recent denmark
cells, the planet sections and the spill-lanes and sort-seam sections are
all measured on bygg. The one description of bygg, at the head of "Planet
phase12 way-index faults", says "24 threads, 28 GB RAM", while the stored
bygg cells of 2026-12-01 record `res_threads` 32 and the newer section
headers say "bygg 32 threads". A reader comparing figures across sections
cannot tell which host shape produced them. Add bygg to "Hosts" with its
current shape, and date the older thread count where it is quoted rather
than restating it as current.

## docs/guide/install.md claims madvise and fadvise I/O hints the code no longer has

Filed by the spar accountant from the partition-merge scout's report. The
platform paragraph of `docs/guide/install.md` says "The pipeline uses
`madvise` and `fadvise` I/O hints". No such call exists in `crates/lib/src`:
the hints added in February 2026 (sequential on sort chunk readers,
DONTNEED on written and exhausted chunks) were all reverted after a 3.5x
regression bisected to MADV_HUGEPAGE on the node index, and the
partition-merge landing of 2026-12-02 tried a whole-extent WILLNEED on
merge reads and did not keep it. The guide sentence should drop the hints
claim, keeping positional reads and the 4K-aligned layout.

## AGENTS.md says the bench store is not in git, but results.db is tracked

Filed by the spar accountant from the ordered-writer scout's report.
AGENTS.md "Benchmarks" says "The bench store is not in git, so copy numbers
a spec cites into the spec or `reference/performance.md`", while
`.brokkr/results.db` is tracked and CLAUDE.md has it ride along with every
commit. The advice to copy numbers still holds for another reason: brokkr
plans to stop reading results.db and sidecar.db on or after 2026-12-10,
after which stored sidecar counters are unreadable. Reword the AGENTS.md
sentence to give that reason rather than a false one.

## README.md gives the wrong range and codec for --compression-level

Filed by the spar accountant from the brotli-encoder scout's report. The
README usage table lists `--compression-level 0-10` as "Gzip compression
level (default: 6)". `reference/cli.md` documents `<0-11>` as the MVT base
level for either codec, validated per codec by the library (gzip 0-9,
Brotli 0-11), and the CHANGELOG records gzip above 9 as a config error and
brotli 11 as accepted. The 0-10 range dates from when one range mapped to
both codecs. Correct the README row to match `reference/cli.md`.

## AGENTS.md names the Shortbread fixtures at a path that does not exist

Filed by the spar accountant from the POI label scout's report. AGENTS.md
"Conventions" says "Shortbread spec fixtures: `tests/fixtures/` (YAML)",
but there is no repository-root `tests/`: the fixtures moved with the
workspace split and live in `crates/lib/tests/fixtures/` (`shortbread.yml`,
`shortbread.spec.yml`). The doc comment in `shortbread/types.rs` that names
`tests/fixtures/shortbread.yml` is crate-relative and correct. Give the
AGENTS.md line the crate path.

---

# Follow-ups from relation assembly

- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
