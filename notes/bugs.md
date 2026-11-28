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

## Fast rect clip snaps outer and hole crossings independently

Arithmetic traces, not reproduced in a build. `clip_shape_rect_fast` in
`geometry/poly/clip_rect.rs` rounds each ring's cut crossings on its own,
which moves the edges leaving the cut. Two residues remain after the
multi-outer-with-holes case was sent to the exact boolean:

- Single outer: an uncut hole vertex strictly inside the original shell can
  end up outside the snapped shell. Trace: outer (-15,11) (20,-18) (20,20)
  (-15,20), hole (7,-7) (8,-4) (8,-6), cut at x >= 0; the edge from the
  snapped crossing (0,-1) passes above (7,-7). The hole attaches unchanged,
  and NonZero fills the protruding wedge (outer 0, hole -1). Descendants
  inherit the unnormalized fragment, and a later boolean fallback keeps the
  wedge as part of its subject.
- No holes: two snapped outers of one shape can overlap in their interiors
  with disjoint bridges. Trace: outer (-25,-40) (53,-40) (53,25) (-19,19)
  (-15,22) (28,23) (30,24) (30,40) (-25,40) at x >= 0; the arms overlap
  near x = 27. Each fragment is emitted on its own, so the overlap is not
  dissolved, and the exterior gap the snap closed is lost either way.

Sending every hole-bearing cut to the boolean fixes the first; the second
needs a cut that keeps all rings in one noded topology.

---
