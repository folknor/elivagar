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

## Rect clip attaches a hole to the first outer its first vertex touches

Source reading, not reproduced. When a rectangle clip leaves several outers,
`geometry/poly/clip_rect.rs` assigns each hole to the first component whose
outer contains `hole[0]` under `point_in_contour`, which counts the boundary
as inside. A hole whose first vertex lies on a different outer's boundary
(rings meeting at a shared point, or rounding onto a neighbour's edge) is
attached to that outer without a second probe; the "not inside any outer"
fallback to the boolean covers only the case where every probe misses. A
probe that is strictly inside, or a fallback when the probe is on any
boundary, would remove the ambiguity. The earcut oracle's misattached count
is the check that would see it.

---
