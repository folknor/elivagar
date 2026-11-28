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

- Way world-copy selection (`antimeridian_shifts_for_bbox` in emit.rs)
  tries only shifts 0 and one world either way, from strict bbox tests. A
  lifted way, winding or not, whose excursion reaches further than one
  world from the base world loses that content, even at net winding one
  (lifted longitudes -170 out to 550 and back to 190). A way ending at or
  near x 0 or 1 gets no copy for the neighbouring tile's buffer, so the
  buffer continuation across the seam is missing. Selection would need to
  follow lifted extent and buffered coverage, and to bound pieces so a
  distant vertex cannot make a visible copy unrepresentable.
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
