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

## Neighbours on different rect-clip routes diverge at corner cuts and the gap grows with descent

Reproduced in a unit probe, not yet measured on real data. The tie rules
are not the cause: an edge crossing ONE line of a rect got identical
crossings from the fast clipper and the boolean in 20000 random edges,
including about 100 exact half-integer ties. The cause is the fast path's
four sequential passes: on an edge crossing two lines of one rect (a
corner cut) the second crossing is computed from the first, already
rounded, crossing, while the boolean crosses the original fragment edge.
About 10 percent of corner cuts disagree; example edge
(1937,1251)-(2285,1254), rect x >= 2000, y >= 1253: fast x=2143, boolean
x=2169 (exact). Along the cut this can be tens of units for a shallow
edge; across the shared edge it is about one unit.

It compounds: each later cut re-rounds from the diverged endpoint, at most
one unit along the cut per cut (a level can cut both axes). Constructed
case, z14 base units relative to a z11 cell origin, shared edge
(-3617,-4167)-(3521,4019), following the upper-left descendants: the z11
corner gives x -877 fast versus -876 boolean, then -431/-429, -208/-205,
-97/-93 at z12 to z14 with both neighbours on the fast path; at visible
x=128 the edges are about 2.84 units apart across the edge, about 0.18 px
on a 256 px tile. Fixture: fast side a, b, (9000,4019), (9000,-4167);
fallback side a, b, (3521,9000), (-2000,9000), (-1024,7000),
(-2500,6000), (-3617,9000), whose outside tangency at (-1024,7000) makes
the fast x pass refuse it (arithmetic checked, fixture not executed).

Next: count mixed-route neighbour gaps inside visible tiles on real data
(ocean pieces in the z8-z14 per-piece pass and landuse neighbours are the
candidates). If it pays, the candidate fix is carrying each edge's source
segment and surviving parameter interval through descent and computing
every crossing on both routes from it, with exact parameters deciding
which side of a corner the edge crosses; the snap certificate's triangle
base then has to cover the current-segment exact crossing too. Pre-noding
the fallback with the fast crossings was rejected: it feeds the boolean the
deformation that made the fast path refuse. A boolean-only route does not
help either, since it still clips rounded parent fragments.

---
