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
- The node emit context passes `fanout_caps: &[]` (phase12/nodes.rs),
  while `emit_match` indexes the slice by layer for every polygon match.
  It holds only because node rules never match polygons; a polygon match
  on the node path would panic rather than emit uncapped. Give every
  context a full cap slot table, or make the node context unable to reach
  the polygon arm.
- The three `antimeridian_wrapped_*_emits_both_seam_tiles_without_duplicates`
  tests (emit/tests.rs) hand-write the world-copy loop around
  `way_world_shifts` instead of driving `emit_match`, so they do not run
  the production loop, its cap planning or its unrepresentable-copy
  counting. The multipolygon one applies the way selector to a
  multipolygon fixture, a path production no longer has: relation
  components go through `relation_world_shifts` in the `emit_match` Area
  arm. Drive all three through `emit_match` with the matching
  `FeatureGeometry`.
- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
