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

## STR-047 - The paint-order competitor survey describes a key that no longer exists

`notes/paint-order-competitors.md` opens with a status line saying the
paint-order key landed in `src/shortbread/paint_order.rs`. That file was
dissolved when land and street kinds became typed (the rank now lives in the
`paint_rank` methods in `crates/lib/src/shortbread/land.rs` and `streets.rs`),
and the path predates the workspace split. The survey also records that
elivagar adopted neither elevation-major order nor the OSM `layer` tag;
streets now order elevation first by the clamped `layer` tag, then bridge or
tunnel, then class, then link, and water_lines order by the `layer` tag.
Proposed: reword the status line to name the owners without hard-coding
paths that drift, and mark the adoption notes as superseded, or delete the
survey if it no longer earns its place.

---

# Follow-ups from relation assembly

- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
