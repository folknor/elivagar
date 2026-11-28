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

## reference/coordinates.md says the topology engine truncates axis-aligned crossings

The rect-clip section of `reference/coordinates.md` ends "The topology
engine uses its own snap arithmetic, including truncation for axis-aligned
segments." Since the i_overlay 9.2.0 snapping port (13615e9) axis-aligned
crossings round to nearest, ties toward zero (`port/cross.rs`, and the
CHANGELOG entry for that port). Reword the sentence to the current rule or
drop the specific.

## OCEAN_POLICY_VERSION is cited at a pre-workspace path

`crates/lib/src/geometry/overlay/mod.rs` (module doc) and the failure
message in `crates/lib/tests/ocean_policy_golden.rs` name
`src/ocean/policy.rs`; the file is `crates/lib/src/ocean/policy.rs`. The
golden test's message is what a developer reads when the digest moves, so
the path should resolve from the repository root.

---

# Follow-ups from relation assembly

- A closed way that winds the world (`lift.winds`) still gets
  `area_sq_meters` in phase12 ways. `lift_way` closes it in the lifted plane
  by an artificial edge back to the first lifted vertex, so its boundary
  label area is that planar ring's, not the spherical cap it may bound (a
  constant-latitude loop measures zero). The caller needs an interior
  convention or should skip area for winding ways.
- The pre-quantization role inference sample can accept a crossing inner
  when its first off-boundary sample lies inside the shell.
- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
