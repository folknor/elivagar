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

## STR-048 - Root TODO.md is tracked although todos live in notes/

`TODO.md` at the repository root is tracked and still holds open ideas
(lake and river centerlines, Wikidata name enrichment, Natural Earth
low-zoom layers, simplification-seam re-evaluation), while the document
folder rules put todos in `notes/todo.md`. Move what is still open into
`notes/todo.md` or the matching `notes/` document and delete the root file,
or record why it stays.

Reported by the BUG-070 scout.

## STR-049 - serde_core alloc splits product and tooling builds

The release fingerprints for `brokkr run tilegen --dry-run` and
`brokkr run corpus --help` show different `elivagar` library artifacts.
Both resolve `serde_json` with `float_roundtrip` and `raw_value` through
`pbfhogg` 0.7.0. The corpus build also pulls in `toml`, which enables
`serde_core/alloc`. The CLI build has only `serde_core`'s `result` and
`std` features. The extra feature changes the `serde`, `serde_json`,
and `pbfhogg` fingerprints that the library links against.

Cargo caches both variants. Any attempt to share the library artifact
between these builds should check the `serde_core` feature sets and the
resulting release fingerprints.

## The 2026-11-16 planet assemble core count names the wrong host

`reference/performance.md`, "Planet assemble and close (2026-11-16, bygg,
script bench)", says reader count is not what holds assemble at "~17.6 of
24 cores". Those cells (`23e3f4a9`, `f5462f22`, `a2dfe2fa`) ran on bygg,
which records `res_threads` 32, and their sidecars show no Avg Cores or
user time, so the figure has no source in the stored cells. 24 threads is
plantasjen's count. Find where 17.6 came from, or reword the sentence to
drop the unsourced core count.

---

# Follow-ups from relation assembly

- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
