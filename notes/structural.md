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

---

# Follow-ups from relation assembly

- An out-of-interval vertex can suppress a visible way copy. Each world
  copy (`way_world_shifts` in emit.rs) quantizes the whole lifted way, so
  a way spanning roughly 15 or more worlds of longitude has copies refused
  whole (`osm_line_copy_unrepresentable`, `osm_polygon_copy_unrepresentable`)
  although their visible part fits. Keeping them needs a wide integer
  source with a per-copy representability check, plus a way to render or
  safely reduce a copy that still exceeds the overlay interval. Slicing per
  world was refused: it changes simplification and line identity for every
  crossing way.
- Fanout caps are evaluated per world copy, while reference/cli.md
  describes them per feature. Each way copy and relation component copy
  gets its own cover count, cutoff and cap events, so a seam polygon can
  pass cap 1 in each edge column and touch two tiles, and refused copies
  can count `capped_features` more than once per feature and zoom. Either
  evaluate the union of the copies' covers once per zoom, or document the
  unit as the copy.
- A zero-net closed way lift spanning a world or more (out one world and
  back) is not winding, so it still fills and measures as a planar ring
  that can overlap its own world copies. Relations refuse that span; ways
  do not. The exact half-world tie keeps its signed delta, so whether a
  ring through the antimeridian winds can depend on whether a vertex is
  written as +180 or -180.
- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
