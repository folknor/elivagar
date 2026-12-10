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

# Profile

Where the published Shortbread 1.0 text is silent, the profile and both
reference generators (`research/planetiler` with `planetiler-shortbread`,
`research/shortbread-tilemaker`) still differ.

## BUG-090 - Boundary and water precedence departures the 1.0 text leaves open

Three behaviours differ from both references with no 1.0 sentence to
settle them. Boundary relations count toward `boundaries` without a
`type=boundary` gate (`pipeline/phase12/prepass.rs`, `boundaries.rs`),
where both references require it. A way's own `boundary=administrative`
plus `admin_level` draws a line with no parent relation, where both
references draw only relation members; the Planetiler sample schema matches
way tags as elivagar does. In `water_polygons`, the row order in
`water.rs` makes `natural=water` win over `landuse=reservoir` or `basin`,
where both references give reservoir and basin priority. Each is an output
change and a corpus rotation; decide against the references and the 1.1
text, which adds the type gate.

---

# Tooling

## BUG-087 - The build stamp reads HEAD apart from the source digest

`crates/lib/build.rs` takes the commit with one `rev-parse HEAD` and the
digest and dirty flag from the recipe's two agreeing passes. A checkout or
amend between those reads stamps a digest beside the wrong commit. The
devkit store's working-tree reading brackets the digest with two HEAD reads
and refuses on a move; the stamp does not. The window is one build script
run, so it is rare, but the stamp is what the store now matches against.

## BUG-088 - corpus bless warns on, but accepts, a build of unknown dirtiness

Bless refuses `dirty: true` and only warns on a null or absent flag. The
devkit store no longer admits such a build, but `bless --file` can still
hand one in, and a baseline blessed from it carries an unproven build. If
blessing should require a known-clean build, the refusal belongs in bless
itself (`crates/corpus/src/gate/corpus/mod.rs`).

## BUG-089 - Devkit tests keep scratch in CARGO_TARGET_TMPDIR

`crates/devkit/tests/common/mod.rs` `scratch()` puts test scratch under
cargo's target tmp dir, where the move to `brokkr-test-scratch` put every
other test's; that move did not touch the devkit tests.

---

# Emission and lines

## Point-on-surface breaks scanline ties toward the polygon's north edge

`geometry::surface::point_on_surface` keeps the first of equally long
scanline intervals with a strict `>`, scanning from the bbox minimum y
(north in normalized Mercator). Label input now lies on the base grid, so
grid rectangles, common for buildings, tie exactly on all five scanlines and
their labels sit one sixth of the height below the north edge rather than at
the middle. The landing that snapped way rings moved 3955 Denmark z14
`pois` by 65 units or more; exact ties are the expected cause, not
confirmed per feature. JTS `InteriorPointArea`
(Planetiler's point-on-surface) scans near the bbox middle. A central tie
preference would be an output change on placement quality alone; it needs an
owner decision.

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

## Four ocean-changing rect-clip landings have had no visual check

The human visual check is one of the two standing ocean gates (AGENTS.md
"Oracles"), and none of the rect-clip landings that bumped
OCEAN_POLICY_VERSION has had it: 868d534 (v12, hole ownership deferred to
the boolean), 4f4a038 (v13, per-pass snap certificate), 7514b47 (v14,
one-sided sweep base) and the v15 landing (split holes attached by
checked separation). Each rebuilt the world artifact and rotated the
denmark corpus on earcut, ring-cap and regress evidence alone; the regress
reads were 373 tiles for v12, 15,878 and 15,511 tiles with about
18,000 structural moves each for v13 and v14, and 6,056 tiles with 7,689
structural moves for v15, mostly ocean, with ocean displacements up to
about 4300 units at z12 to z14 and tens of ocean features unmatched. Two
v15 unmatched features were read and are benign (a sliver regrouped into
its neighbour of the same id, a buffer sliver split off). The
debt was recorded only in the untracked spar session ledger, so nothing in
the repository or bz carried it. elivagar#6 is the open visual check of the
wave 7 band change, a different change, and does not mention these.

To check: render the most-moved ocean tiles of the current denmark build
against a surviving archive from before each change (only the previous
world artifact generation is retained beside the current one) with
`brokkr run elivagar -- svg`, ocean layer, and look for seam
wedges, holes poking out of shells, lost or doubled fill at cut lines.
`regress --overlay` with `overlay-rank.mjs` ranks the pairs.

---
