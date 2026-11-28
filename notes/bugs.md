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

## BUG-006 - pbfhogg's geocode scanner misses duplicate string-table entries

Reported by the shortbread-matching hunter; in pbfhogg, not elivagar.
`resolve_tag_indices` (`research/pbfhogg/src/scan/way.rs`) records only the
first id per literal and matching compares ids, so a later dictionary entry
with identical text is missed.

## BUG-070 - The POI value lists are neither Shortbread 1.0's nor recorded as a chosen extension

`shortbread/pois.rs` matches values Shortbread 1.0 does not list (amenity
parking, bicycle_parking, bus_station, charging_station, fuel, ice_cream,
kindergarten, swimming_pool, taxi; leisure dog_park, playground,
miniature_golf; man_made mast, water_tower; shop car_parts, car_repair,
confectionery, pet; tourism attraction, gallery, museum; four extra
emergency values; natural peak, volcano and mountain passes) and misses 23
it does (`fixture_tests.rs` `missing_poi`; amenity dog_park and playground
are spec values under `amenity`, which the profile reads under `leisure`).
Only charging_station is on record as a deliberate extension (eab1cb4).
Because `would_match_poi` also excludes an element from `addresses`, each
extension moves addresses into `pois` too. Needs an owner decision: a
spec-exact baseline with named opt-in extensions, or the current list
declared as the profile. The spec harness pins parking as the one example
that exercises it.

## BUG-076 - area=yes still draws the line of an identity-closed way too short to be a ring

`pipeline/phase12/ways.rs` reads a way as `ClosedWay` only when its source
endpoints are one node, both resolve, and at least four points remain. An
identity-closed way with fewer points (a 2 or 3 ref out-and-back, or a
longer ring shortened below four by missing refs) is matched as `OpenWay`,
so `Hits::apply_closed_way_area_tag` never runs and `area=yes` keeps its own
line. Planetiler separates source closure from polygon eligibility:
`canBeLine` is false there for any id-closed way with `area=yes`. Fixing it
needs a source-closure input beside `OsmGeomType`, threaded to both the
area-tag rule in `match_element` and the boundaries matcher's `own_line`
check (which must keep a boundary relation's line on such a member).

## BUG-073 - Four sample-schema zoom overrides are pinned as divergences with no recorded decision

`shortbread/fixture_tests.rs` `expected_zoom` replaces the sample schema's
override zoom with the profile's for `water_polygons_labels` (always 14),
`streets` `motorway_link` and `trunk_link` (9), `land` natural `beach` and
`sand` (11), and `place_labels` with `capital=4` (town 7, city the fixture
zoom, otherwise 10). The strict-harness settlement adjudicated the
divergences the spec examples exposed against the Shortbread 1.0 text,
but not these: each needs the same check (text wins over the sample),
then either a profile fix or a comment at the pin saying why it stays.

## BUG-074 - The railway table in the spec-divergence note misstates narrow_gauge with service

`notes/website-spec-divergences.md` gives elivagar z10 for `narrow_gauge`
with `service=*`, but `streets.rs` `street_match` moves both rail and
narrow_gauge with a non-empty `service` to z8, so that cell should read z8.
The note also predates the ruling that the Shortbread 1.0 text wins over
the sample schema; its "match Planetiler" decision for the inverted rail
zooms has not been re-read against that ruling.

## BUG-075 - water_lines is not ordered by the OSM layer tag

Shortbread 1.0 says `water_lines` features are sorted by their OSM `layer`
tag, ascending (default 0). The layer has no order today. Unlike the
label orders, which `tile_model::compile_layer` applies to the finished
features, this cannot be a final sort: `layer` is not an output attribute,
and the line merger can join lines from different strata into one feature
before any sort sees them. The order has to reach the sort key or the
merge grouping, for example as a paint rank derived from the clamped
`layer` value.
---

# Emission and lines

---

# Polygon engine

## Neighbours on different rect-clip routes can disagree on a shared edge, and descent compounds it

Reproduced by arithmetic and unit probes, not measured on real data. The
mechanisms (reference/coordinates.md "Tile coordinates" states them):

- Single-line ties differ. Triangle (10,10), (51,30), (80,30) cut at
  y >= 20: exact x=30.5, fast 31, engine 30 (rect side as target, ties
  toward zero). The engine's tie rule follows its segment order, so no
  change to `crossing_point` can match it: with the rect's left bound moved
  to 20 the diagonal becomes the target and the engine gives 31. The old
  20000-edge probe that found no single-line disagreement missed this.
- Corner cuts: the fast path's later pass crosses the first pass's rounded
  point (edge (1937,1251)-(2285,1254), rect x >= 2000, y >= 1253: fast
  2143, direct 2169), or classifies the rounded point as inside and emits
  no crossing ((1840,1251)-(2240,1255): the x crossing (2000,1252.6) rounds
  to y 1253, exact entry is (2040,1253)).
- Path dependence: descent clips rounded parent fragments, so even one route
  drifts from a direct clip ((0,0)-(10,3): parent x=2 then child x=4 gives
  y 2, direct gives 1). A constructed mixed-route edge grows from one unit
  at z11 to about 2.84 units across the edge at visible z14 (about 0.18 px);
  fixture edge (-3617,-4167)-(3521,4019), fast side a, b, (9000,4019),
  (9000,-4167), fallback side a, b, (3521,9000), (-2000,9000),
  (-1024,7000), (-2500,6000), (-3617,9000) (not executed). No general bound.

Fix shape (sparred): an exact rectangle clip, one pass against the whole
rect with exact edge parameters and a boundary graph handling corner hits,
on-line runs and holes under the fill rule, with exact clip state carried
through descent and rounding only at emission. Open before it can be
specified: the fallback must produce the same exact representation (the
current overlay snaps, re-nodes and drops collinear vertices per shape), and
where independent rounding at emission cannot keep a shared boundary the
repair has to be shared by both neighbours, which the per-feature OSM and
z8-z14 per-piece ocean paths have no meeting point for. Rejected: within-cut
provenance in the four passes (still classifies rounded vertices), a shared
tie rule (moves the disagreement), pre-noding the fallback with fast
crossings, boolean-only cuts (keeps rounded-parent drift and per-shape
repair, and the boolean dominated descent before the fast path), and a
corner-mismatch counter as a gate on the fix (misses suppressed crossings,
ties and incidence changes).

## Three ocean-changing rect-clip landings have had no visual check

The human visual check is one of the two standing ocean gates (AGENTS.md
"Oracle discipline"), and none of the three rect-clip landings that bumped
OCEAN_POLICY_VERSION has had it: 868d534 (v12, hole ownership deferred to
the boolean), 4f4a038 (v13, per-pass snap certificate) and 7514b47 (v14,
one-sided sweep base). Each rebuilt the world artifact and rotated the
denmark corpus on earcut, ring-cap and regress evidence alone; the regress
reads were 373 tiles for v12, and 15,878 and 15,511 tiles with about
18,000 structural moves each for v13 and v14, mostly ocean, with ocean displacements up to
about 4300 units at z12 to z14 and tens of ocean features unmatched. The
debt was recorded only in the untracked spar session ledger, so nothing in
the repository or bz carried it. elivagar#6 is the open visual check of the
wave 7 band change, a different change, and does not mention these.

To check: render the most-moved ocean tiles of the current denmark build
against a surviving archive from before each change (the v13 world
artifact is retained beside the current one; older ones are not) with `brokkr run elivagar -- svg`, ocean layer, and look for seam
wedges, holes poking out of shells, lost or doubled fill at cut lines.
`regress --overlay` with `overlay-rank.mjs` ranks the pairs.

---
