# Bugs

Defects the 2026-11-17 performance hunt turned up while reading the hot path.
Each is a hunter's source reading; none was reproduced. The fix pass should
expect some to be wrong. The raw reports are in the commit preceding the one
that added this file. Performance findings are in `notes/performance.md`.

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

# Ingest

## BUG-005 - pbfhogg's two element iterators visit plain and dense nodes in different orders

Reported by the shortbread-matching hunter. `for_each_element` visits plain
nodes before dense nodes within a group; `elements()` visits dense first
(`research/pbfhogg/src/read/block.rs`). Elivagar's node worker uses the former
and the sorted node store requires strictly increasing ids, so a group mixing
both representations behaves differently between the APIs. Blocks switching
to metadata-skipping iteration.

## BUG-006 - pbfhogg's geocode scanner misses duplicate string-table entries

Reported by the shortbread-matching hunter; in pbfhogg, not elivagar.
`resolve_tag_indices` (`research/pbfhogg/src/scan/way.rs`) records only the
first id per literal and matching compares ids, so a later dictionary entry
with identical text is missed.

## BUG-026 - The profile disagrees with the Shortbread spec fixtures in several places

Found when the spec harness was made strict (the discrepancies are pinned as
named exceptions in `shortbread_tests.rs` and `shortbread/fixture_tests.rs`, so
the harness passes; each needs a decision: fix the profile, or keep and
document the divergence):

- The address polygon fixture expects integer `123`; the profile keeps the
  house number as text `"123"`.
- The dock fixture expects `way_area`; the profile omits it on water polygon
  matches.
- Closed dam and pier ways also match `dam_lines` and `pier_lines`.
- Parking polygons also match `pois`, for both input geometries.
- Named pedestrian polygons also match `streets` and `street_labels` as closed
  ways; the pedestrian bridge case (`highway=service`) also matches `streets`.
- All five boundary label examples also match `boundaries` as closed ways.
- The fixture gates `tunnel` and `bridge` at z11 on water lines, water line
  labels and street polygons; the profile leaves them ungated, which changes
  visibility below z11 on water lines. `streets.rail` is also ungated (the
  layer starts at z5).

Several of these (the extra line and street matches) may be deliberate
profile choices; nothing records which.
---

# Emission and lines

---

# Polygon engine

## Neighbours on different rect-clip routes may round a shared edge differently

Not reproduced. `intersect_shapes_with_rect` picks the fast clipper or the
exact boolean per shape, and reference/coordinates.md documents different
rounding rules for the two (fast: displacement from the endpoint with the
smaller clipped coordinate, ties away from zero; overlay: from the target
segment's first endpoint, ties toward zero). Two shapes sharing an edge
that crosses a cut can therefore get different crossing points when one
takes the fast path and the other falls back, leaving a one-unit sliver or
overlap along the shared edge. Predates the snap certificate, which only
moves which shapes fall back. Measure whether it occurs (e.g. seam-probe
on ocean or landuse neighbours) before designing a shared rule.

---
