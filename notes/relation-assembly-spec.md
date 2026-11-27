# Relation assembly by node identity and integer parity - implementation spec

Written against `reference/technical-implementation-spec.md`. Spawned from
three entries: `notes/structural.md` "Assemble OSM multipolygons in integer
space" and "Closed-line simplification depends on the source start vertex"
(the relation-ring residue), and `notes/consolidations.md` "What identifies a
vertex across features?". The design was settled in a spar with a codex
partner. Section 2 records what was rejected and why. The scout inventory at
`.plans/scout-str019.md` was checked claim by claim. Where it was wrong, section
1 says so.

## 0. Outcome in one paragraph

Relation members arrive as exact E7 coordinates plus their endpoint node ids.
A member graph decides which edges survive: three passes over endpoint id,
then exact-E7 salvage, then a mixed-role pass. Bridges and odd-degree
remainders follow explicit, member-order-independent rules. One integer
longitude lift places every vertex and refuses world-winding relations.
Cycles are then split at repeated vertices, and each gets a role from
pre-quantization Mercator containment where its members do not fix one. Each
connected same-role network is filled by an even-odd integer overlay over a
canonical segment set. Within a role-assigned network that makes the fill
independent of how cycles were decomposed; the roles themselves can still
follow the decomposition where pass 3 splits a junction (section 3.7).
Regions are paired to their hosts by exact region containment, each
candidate aligned by whole world widths.
Each host minus its holes becomes the final components. These are normalized
`Polygon<Base<14>, Normalized>` values that the pyramid consumes directly,
translated in exact integer world widths. Pins become index-parallel masks.
Every float identity key is deleted: `merc_point_key` at 1e12 and
`multipolygon::quantize` at 1e9. The way path also adopts the same integer
lift rule. The landing is an intended output change, and the denmark corpus
rotates with it.

## 1. Survey of the ground (verified at HEAD 06f2594)

### 1.1 The current relation path

- `pipeline/relations.rs::prepare_relation` reads each member with
  `WayIndexReader::get`, which returns `Vec<LatLonE7>`. It projects every
  coordinate through `projection::project_e7` into `MemberWay { role:
  WayRole, coords: Vec<Point> }` (asserted 32 bytes). `WayRole::from_str`
  shadows `FromStr` naming without implementing the trait.
- `process_prepared_relation_into` runs `multipolygon::assemble_wrapped`
  and then `emit::relation_shared_vertex_keys`. It computes the
  label-zoom area with `geometry::polygon::area_sq_meters` per component
  minus holes, and the labels with `multipolygon::relation_label_point`.
  For each `RelationPolygon` it clones outer and holes and runs
  `unwrap_antimeridian_path(.., false)` on each, then calls `emit_match` with
  `FeatureGeometry::Area`. That unwrap is a no-op on rings that
  `unwrap_ring` already unwrapped, apart from exact half-world float edges.
- `multipolygon.rs` (crate-private module):
  - `separate_by_role` puts members into outer, inner and unclassified
    buckets.
  - `join_ways` is a greedy two-pass chain joiner keyed on `quantize`
    (x/y times 1e9, rounded to i64).
  - `unwrap_ring` walks from the joined chain's start. This is the
    start-dependence residue.
  - `classify_unclassified` uses containment depth.
  - `ensure_outer_orientation` and `ensure_inner_orientation` use the f64
    shoelace.
  - `sort_rings_deterministic` (via `normalize_ring_start`) and
    `ring_sort_key` order rings by 1e9 keys.
  - `pair_rings` picks the smallest containing original outer through
    `containment_shift` and `ring_contains_ring` (a single off-boundary
    sample). Orphan inners are reversed and promoted.
  - Discards are counted in `AssemblyStats`, published to
    `telemetry::MULTIPOLYGON`.
- `emit.rs`:
  - `merc_point_key` rounds Mercator x/y times 1e12.
  - `relation_shared_vertex_keys` counts keys per member occurrence and
    excludes the closing vertex.
  - `relation_vertex_is_pinned` accepts whole-world translations through
    `rem_euclid`.
  - `emit_multipolygon_feature` calls `OSM_GRID.quantize_pinned_into(outer,
    inners, pin_test, ..)` and then `emit_shape_pyramid`.
  - `emit_match` copies the f64 rings for each of the world shifts 0, +1
    and -1 (`antimeridian_shifts_for_bbox`).
  - The single-way polygon path, `emit_polygon_feature`, turns its
    index-parallel mask into a 1e12 key set (`fill_pin_keys_from_mask`) and
    then tests every vertex by key.
- `geometry/poly/frame/grid.rs::quantize_pinned_into` takes a
  `pin_test(&Point)` closure. `PinnedRingMut::push_nonduplicate` ORs flags
  when consecutive points collapse, `remove_closing_duplicate` ORs the
  closing flag into the first, and `orient` reverses flags with points.
  `PinSet<Sp>` is `FxHashSet<(i32, i32)>`, keyed by base coordinate.
- `geometry/poly/pyramid.rs::root_fragments` copies its input into a draft
  and runs `boolean::normalize_into` (NonZero) before choosing roots.
- The overlay port (`geometry/overlay/port/`) keeps only `FillRule::NonZero`
  and `OverlayRule::{Subject, Intersect}`. EvenOdd, Difference and the other
  rules were pruned. The `i_overlay` 9.2.0 dev-dependency is the
  differential oracle, and its source is in the cargo registry. The
  `research/iOverlay` checkout is absent (elivagar#10).
- The way path, `phase12/ways.rs::process_planned_way_into`, holds
  `coords_e7` and `resolved_node_refs` together. It puts member coordinates
  into the way index (`acc.way_puts`), projects them, and calls
  `unwrap_antimeridian_path(points, is_closed)`. For closed rings that call
  goes through `unwrap_antimeridian_cycle` from a `least_rotation` canonical
  anchor over Mercator points. The way index, `way_index.rs`, is a per-run
  temporary: `encode_way` writes a varint count, the first coordinate raw,
  then zigzag deltas, with no node ids. Nothing persists it across runs, so
  the format may change freely.
- `project_e7` clamps latitude to the Mercator band, so distinct polar E7
  nodes can project to one point.

### 1.2 Claims in the entries, checked

- "Fixes the inner-ring pairing defect by construction" is stale. d561180
  already fixed it, with the off-boundary sample, the smallest containing
  outer, and role-less rings by depth. This spec does not rely on that
  claim. Section 3.4 states the remaining pairing changes on their own
  merits.
- The CON-018 aliasing claim holds. 1e-9 of the Mercator unit is about 4 cm
  at the equator, coarser than E7's roughly 1 cm, so distinct nodes can
  share a key or straddle a rounding boundary.
- "Keyed on node ids" had no source: the way index stores no ids (scout L6,
  verified). This spec adds endpoint ids, two per member way.
- CON-018 points to "notes/structural.md (pinned rings)" for the pin-flag
  side, and no such entry exists (scout L3). The flag side is landed work:
  `PinnedRings` and `Pinned`.
- The scout's history shows no earlier attempt at integer assembly.
  `notes/rendering-fix-log.md`, named by the spec contract as the failure
  ledger, does not exist in this checkout. `reference/rendering-postmortem.md`
  has no relation or fill-rule entry relevant here; its evenodd mention
  concerns SVG rendering.

### 1.3 Defects found during the spar (all verified against the code)

1. **The joiner depends on member order at articulation vertices.** Take two
   triangles that touch only at A, one member per edge. With members in the
   order AB, BC, CA, AD, DE, EA, the joiner closes two rings. With the order
   AB, BC, AD, DE, CA, EA, `append_way_to_chains`/`attach_way` builds a
   single walk A-E-D-A-B-C-A. Components, labels, zoom start and fanout all
   differ between the two.
2. **Ambiguous junctions can fill the wrong region.** Take four paths
   between the same two endpoints. The intended fill is two lenses, but any
   pairing chosen by key order (P1 with P3, P2 with P4) fills the strip
   between them. No choice of walk is correct. Only parity of the edge set
   is.
3. **The relation unwrap depends on the start vertex** (the STR-046 residue).
   For ordinary rings the choice of world copy also feeds
   `area_sq_meters`, so it can change `way_area` and the label min zoom.
4. **World-winding rings get an arbitrary planar closing chord** and no
   defined filled side.
5. **Exact half-world ties disagree between projection arithmetic and E7.**
   An E7 delta of exactly 180 degrees projects to a normalized delta of
   0.5000000000000001.

### 1.4 Dependents

- `relation_label_point` and `area_sq_meters` (label zoom) consume the
  components.
- `polygon_zoom_plan` (`polygon_z_start` on the Mercator bbox) and
  `polygon_z_bottom_after_caps` act per component.
- The telemetry counters are in `telemetry::MULTIPOLYGON`.
- Tests construct `MemberWay`, `WayRole`, `merc_point_key` and
  `FxHashSet<(i64,i64)>`. They live in `multipolygon.rs` tests,
  `emit/tests.rs` and `pipeline/relations/tests.rs`. The scout's list of
  them is accurate.
- `reference/coordinates.md` states the 1e12 key, the relation unwrap
  residue and the whole-world pin lookup as contract.
- AGENTS.md lists `multipolygon.rs` in the module list.
- Ocean never calls `multipolygon.rs`. It shares only `poly/`, and the new
  overlay rules do not change any path ocean takes, so `OCEAN_POLICY_VERSION`
  is untouched.

## 2. Shapes considered

- **A. E7 topology with Mercator geometry and today's pairing** (my opening
  position). Assembly is keyed on E7, everything after projection stays in
  f64, and the greedy joiner is kept. Rejected. It kept defects 1 and 2
  (any walk-based decomposition is wrong at ambiguous junctions), and
  attempts to fix them inside the graph with angular sector parity failed
  over and over. Odd-degree vertices claim one half-edge twice. Coincident
  projected positions under different ids hide sectors. Mixed-role
  networks need precedence rules. Each fix was a planar face resolver on f64
  angles with preconditions it could not check. The engine already owns
  exact planar resolution.
- **B. Base-grid assembly.** Join on quantized base coordinates, the base
  cell. Rejected: it aliases distinct nodes far worse than the 4 cm key
  does today, and it collapses rings before roles are inferred.
- **C. Engine pairing with NonZero over the whole relation.** Rejected:
  overlapping explicit outers would merge, an inner outside every shell
  fills under NonZero, and roles inferred after quantization are wrong.
  Two inputs with identical quantized geometry and role tags can need
  opposite fills.
- **D. Containment on E7 integers.** Rejected: lon/lat chords are not
  Mercator chords, so containment would disagree with the rendered
  geometry.
- **Identity by E7 only.** Rejected for joins: two distinct nodes at one E7
  position would join where the topology does not. Ids decide joins. E7 is
  only the salvage key. Interior pins stay keyed on exact E7, because a pin
  means "a drawn location shared by two members", and that is coordinate
  identity.
- **Planetiler-style node-id joining with proximity closure.** Rejected:
  proximity salvage reintroduces a tolerance. Exact-E7 salvage covers the
  duplicated-node closures that today's 1e9 key closes.
- **Periodic fill for world-winding geometry.** Named and excluded as a
  separate capability (section 7). The relation is refused and counted.
- **Chosen: E.** The graph selects edges, the lift places them, the integer
  overlay fills them.

## 3. Target design

### 3.1 Intake: identity

- `relations.rs` gains `enum MemberRole { Outer, Inner, Blank }` and
  `fn member_role(role: &str) -> MemberRole`. `WayRole` and its `from_str`
  are deleted. Any role other than `outer` or `inner` is `Blank`, as `Other`
  is today.
- `way_index.rs`: `WayIndexWriter::put(way_id, first_ref: i64, last_ref:
  i64, coords: &[LatLonE7])`. `encode_way` writes the two refs as absolute
  zigzag i64 varints before the count. They are not delta-coded: node ids
  are unrelated across ways, so a delta gains nothing. A current OSM id
  takes 5 varint bytes, so the index grows by about 10 bytes per indexed
  way; brick 3 measures the phase12 IO delta (sidecar) rather than
  assuming it, which matters on the planet-scale roadmap.
  `WayIndexReader::get -> Option<IndexedWay { first_ref, last_ref, coords:
  Vec<LatLonE7> }>`. `phase12/ways.rs` passes `resolved_node_refs[0]` and
  `resolved_node_refs[last]`, which are present on both the node-store and
  LocationsOnWays paths.
- `MemberWay { role: MemberRole, first_ref: i64, last_ref: i64, coords:
  Vec<LatLonE7> }`. Consecutive equal E7 vertices are dropped at intake.
  Members with fewer than 2 vertices left count as `short_members`. A member
  whose edge is identical to an earlier member's is dropped and counted in
  the new counter `duplicate_members`. Identical means the same endpoint
  ids and the same E7 sequence, in either direction; role is not part of
  identity. The survivor's role is order-free: the explicit role all
  occurrences agree on (blank occurrences ignored), or `Blank` when explicit
  roles conflict, so the cycle takes its role from containment depth
  (3.4.1). "Earlier" never decides anything but which copy is discarded,
  and the copies are then indistinguishable.

### 3.2 Edge selection: what survives

The new module is `geometry/multipolygon/` with these files:

- `mod.rs`: the public crate-internal surface.
- `graph.rs`: passes and walks.
- `lift.rs`: the longitude lift.
- `region.rs`: parity, pairing and composition.
- `label.rs`: the current label and centroid code, moved.

`crates/lib/src/multipolygon.rs` is deleted.

Each pass works on a multigraph whose edges are open members. Closed members
are self-loops: they skip walking but still go through lift validation.

- **Pass 1**, per explicit role bucket. The vertex key is `(node id, E7)`, so
  an id joint whose two occurrences disagree in E7 (possible on
  LocationsOnWays input) becomes two vertices and falls through to salvage.
- **Pass 2**, per explicit role bucket, over pass 1's leftover edges. The
  vertex key is exact E7.
- **Pass 3**, over every remaining edge of every role plus the blank
  members. The vertex key is exact E7.

Each pass runs these steps in order:

1. Prune degree-1 vertices repeatedly.
2. Find bridges with Tarjan's algorithm over edge identity, so parallel
   edges stay distinct.
3. Contract degree-2 paths into chains. The canonical key of a chain is the
   tuple (E7 sequence, sequence of the pass's graph vertex keys along it,
   sequence of constituent member roles), all read in one direction, and
   the direction is normalized to the smaller of forward and reverse. In
   pass 1 the vertex keys carry node ids, so two parallel chains with one
   E7 sequence and different ids are ordered by id. Two chains whose keys
   tie are identical in geometry, ids and roles, so the output cannot
   depend on which one is taken. No member or edge index ever breaks a tie.
4. Make every degree even: while odd vertices remain, drop the
   largest-key chain whose two ends are both odd. If no such chain exists,
   drop the largest-key chain incident to the smallest odd vertex.

Steps 1 to 4 repeat until a full round removes nothing, because a drop in
step 4 can create new degree-1 vertices and new bridges. At the fixed point
every vertex has even degree and no edge is a bridge, so every walk below
closes.

Vertex order ("smallest vertex", "smallest odd vertex") is the pass's vertex
key: `(lon E7, lat E7, node id)` lexicographically in pass 1, `(lon E7, lat
E7)` in passes 2 and 3.

Pruned, bridge and dropped edges carry to the next pass. Whatever is still
unrecovered after pass 3 is counted. `unclosed_chains` is redefined to
count those edges, and the redefinition is documented on the field.

The remaining even graph is walked as follows. Start from the smallest
unused edge. At each vertex take the smallest unused incident edge. In pass
3, first prefer a continuation by role. A contracted chain can mix outer,
blank and inner members, so role is read at the junction, never per chain:
the arrival role is the role of the arriving chain's constituent member
incident to the vertex, and a departing chain matches when its constituent
member incident to the vertex has the same explicit role. A blank incident
member, on either side, matches nothing. Continue until the walk closes.
Every closed walk is then split at each repeated graph vertex into simple
cycles. A self-touching single closed member is one edge and stays one
cycle.

Past edge selection, the pass-1 id distinction has done its job: it decided
joins. Every later stage (lift groups, parity networks, pins) identifies
vertices by exact E7 over all vertices of the selected cycles, interior
vertices included, not graph vertices only. A salvage join is therefore
carried forward simply because its two sides share an E7 position, and a
closed member touching another cycle at an interior vertex joins its
network. One consequence is stated in 3.7: same-role cycles that share an
E7 position fill by parity together even where their node ids differ.

The guarantee is member-order independence. When no same-role continuation
exists, key order decides, and that greedy choice is allowed explicitly.

### 3.3 Lift: where it lies

`lift.rs` owns one rule: wrap when `|dlon| > 1_800_000_000` in E7 units. A
tie does not wrap. All arithmetic is i64.

1. A lift group is a connected component, under E7 vertex identity, of the
   selected edges across every bucket and pass, together with the closed
   members.
2. Within a group, BFS from the group's least vertex by `(lon E7, lat E7)`
   (offset 0) assigns world offsets to vertices along the members. This
   anchor decides the world each group lands in; groups are not aligned to
   each other here. Alignment between groups happens per candidate pair in
   the containment tests (3.4.1, 3.4.3).
3. A conflict means a cycle has nonzero net winding, closing edge included.
   It refuses the whole relation and counts the new counter
   `winding_relations`. So does a lifted group span of one world or more.
4. The lifted E7 is projected once per vertex. `project_e7` gets the wrapped
   longitude, and the offset is added as a whole number of worlds.

The way path uses the same rule. `phase12/ways.rs` computes world offsets
from `coords_e7` and applies them to the projected points. The walk does
not move points: masks and the raw-input source start
(`line_start_required`, pinned at index 0 by `emit_line_feature`) still refer
to source indices. `emit.rs::unwrap_antimeridian_path`,
`unwrap_antimeridian_cycle` and `has_antimeridian_jump` are deleted.

The three `least_rotation` call sites, each stated:

- **Closed-way lift anchor** (today `unwrap_antimeridian_cycle`): becomes
  the least rotation over the E7 cycle, ordered `(lon E7, lat E7)`. E7 order
  differs from Mercator order (y grows southward), so the anchor index can
  move; it matters only for a ring that crosses the seam.
- **`canonical_seam_line`'s physical rotation**: stays `least_rotation` over
  the Mercator points with pins, unchanged, so the emitted rotation of a
  seam line is today's. Only its trigger changes: it fires when the E7 lift
  reports a crossing or a winding, replacing the `has_antimeridian_jump`
  test on Mercator points, including for a winding ring whose bbox lies
  inside the base world.
- **`geometry/simplify.rs` closed-line simplification start**: untouched,
  still over Mercator points. The spawning entry's way-path residue is not
  in scope; this spec removes only the relation-ring start dependence.

Winding closed ways are not refused. The way path keeps today's behaviour:
the lift walks from the canonical E7 start, the unavoidable discontinuity
goes on the edge entering that start, and the closing point is set to the
lifted start, as `unwrap_antimeridian_path` does now. The lift returns a
winding flag so `canonical_seam_line` still fires for it. Pinned by the
brick 3 test `winding_closed_way_puts_discontinuity_at_canonical_start`.

### 3.4 Roles, parity and composition: what it fills

1. **Roles before quantization.** A cycle keeps the role its explicit
   members agree on. A cycle that is all blank, or whose explicit roles
   conflict, takes containment depth among all cycles. Depth is computed on
   the lifted f64 Mercator cycles with today's semantics (`ring_contains_ring`
   with its single off-boundary sample, moved into `region.rs` unchanged). It
   is never computed after quantization: two inputs that quantize to
   identical geometry can need opposite roles. Cycles in different lift
   groups can sit one world apart (a shell over the seam, a hole wholly on
   one side of it), so each candidate pair is aligned first, as today's
   `containment_shift` does: the candidate inner is translated by the whole
   number of worlds that best centres its bbox on the candidate outer's,
   computed in i64 E7 longitude (`round` of the half bbox-centre difference
   over one world). The shift is chosen per pair, never per relation.
2. **Parity networks.** A parity network is a connected component of
   same-role cycles that share an E7 vertex (any vertex, 3.2), after roles
   are assigned. Cycles of one network share positions, so they lie in one
   lift group and need no alignment. For each network:
   - Quantize the edges to the OSM base grid. This is the existing
     `round(v * 2^26)` with the interval check, and the whole relation is
     refused, counted in the new counter `unrepresentable_relations`
     (distinct from `count_unrepresentable_copy`, which counts world
     copies), if a vertex falls outside it.
   - Build a canonical undirected segment multiset. Identical undirected
     segments cancel mod 2 before noding. EvenOdd would cancel them after
     noding anyway (any coincident pair sums to an even count), so this is
     an optimization, not a semantic step; the brick 1 differential test
     runs i_overlay on the uncancelled set to prove the two agree.
   - Normalize the remainder with the new `boolean::even_odd_segments_into`.
     It calls the port with `FillRule::EvenOdd`, which is the i_overlay 9.2.0
     parity strategy ported in brick 1.
   - The output shapes are the network's regions. Each extracted polygon,
     outer contour plus its own holes, is a region of the network's role.
3. **Hosts and holes.** Each inner region is assigned to the outer region
   that contains it with the smallest area. Candidates are prefiltered by
   aligned bbox containment and tried in ascending integer area (ties by
   the 3.4.6 order); the first that contains the inner wins, so the
   Difference overlay runs only on bbox-plausible candidates and usually
   once. Containment is region containment: the inner, translated by the
   pair's world shift (3.4.1, converted to `k * Grid::<14>::SCALE`), minus
   the outer is empty, using the ported `OverlayRule::Difference`, and
   equal regions count as contained, so a collapsed annulus cancels. An
   inner region no single host contains is tested against the union of the
   outer regions whose aligned bboxes overlap it; if that union contains it,
   it is a hole of each of those hosts (an inner straddling outers that
   parity split at an articulation vertex, or two touching outer networks).
   Only inner regions no union contains are promoted to outers. This is
   today's orphan policy, counted in `orphan_inners`. Inner regions are
   assigned per extracted polygon, never per network.
4. **Composition.** For each outer region: the region minus the union of its
   assigned inner regions, each translated by its pair's world shift, in
   one overlay (Difference). The result's shapes
   are the final components, `Polygon<Base<14>, Normalized>`. Separate outer
   networks stay separate hosts, so overlapping outers from different
   networks remain separate components, as today.
5. **Pins.** Pins are counted over exact E7 per member occurrence: closing
   vertex excluded, count of at least 2, and no folding of lon +-180, exactly
   as today. Each relation carries a base-coordinate `PinSet` built by
   quantizing its pinned lifted vertices, each translated by the world
   shift of the region it was composed into. Identity at the consumer
   therefore remains base-cell identity: any vertex of the component that
   lands in a pinned vertex's base cell is treated as pinned. That is
   deliberate and unchanged: the pyramid works on base coordinates, where
   two vertices in one cell are already one vertex, so no finer identity
   exists there to preserve. What this spec deletes is float identity used
   to decide which source vertices are shared, not the base-cell lookup
   downstream.
6. **Ordering.** Components are sorted by base-coordinate bbox, then by a
   lexicographic contour comparison. Each contour is compared from its
   least `(x, y)` vertex in its stored orientation (outer and hole
   orientation as `Normalized` guarantees), outer first, then holes in that
   same order, so the comparison does not depend on where the port starts
   a contour. This replaces `ring_sort_key` and `compare_rings_lex`. The
   order feeds record order, so it must be total.

### 3.5 Emission

- `FeatureGeometry::Area` becomes `{ component: &Polygon<Base<14>,
  Normalized>, pins: &PinSet<Base<14>>, polygon, fanout }`.
- `emit_match` handles relations without f64 copies. The world copies
  `k in {-1, 0, 1}` are chosen by intersecting the translated bbox with the
  world in i64, without `Grid::cover`, which clamps off-world boxes onto
  edge tiles. Component and pins translate together by `k * Grid::<14>::SCALE`,
  with an interval check before narrowing. A failing copy is skipped and
  counted, as today (`count_unrepresentable_copy`).
- A new pyramid entry, `emit_normalized_pyramid`, starts from normalized
  roots and skips the NonZero pass in `root_fragments`. Applied to an
  already composed region that second pass is a geometric no-op, but the
  typed entry makes that explicit. A `debug_assert` in
  `emit_normalized_pyramid` checks that NonZero normalization of the
  component is identity, and the brick 4 test
  `composed_component_is_nonzero_fixed_point` checks it on every fixture.
- `polygon_zoom_plan` reads the component's base bbox. `polygon_z_start`
  gains a base-rect form, and the Mercator-slice form is kept for the
  single-way path.
- Labels and the label-zoom area use the final components dequantized
  (`v / SCALE`). `relation_label_point` keeps its strategies.
- `emit_multipolygon_feature` takes the component and drops quantization.
  `Grid::quantize_pinned_into` takes `masks: &[&[bool]]`, one slice per
  ring and index-parallel, in place of `pin_test`.
  `emit_polygon_feature` passes its mask directly.

### 3.6 Deleted

From `emit.rs`:

- `merc_point_key`
- `relation_shared_vertex_keys`
- `relation_vertex_is_pinned`
- `fill_pin_keys_from_mask`
- `unwrap_antimeridian_path`
- `unwrap_antimeridian_cycle`
- `has_antimeridian_jump`
- the f64 world-copy loop for `Area`

From `multipolygon.rs`, which is deleted as a whole: `quantize`, `join_ways`
and the helpers around it, `unwrap_ring`, `ensure_*_orientation`,
`containment_shift`, `pair_rings`, `sort_rings_deterministic`,
`ring_sort_key` and `compare_rings_lex`.

From `relations.rs`: the second unwrap. `WayRole` is deleted.

### 3.7 Stated limits, written in code and in `reference/coordinates.md`

- **Precondition:** member edges do not cross or overlap away from member
  endpoints, and no member retraces itself. When an input violates this, the
  output is still deterministic and member-order independent, but its roles
  are unspecified. The overlay still resolves its fill exactly.
- **Pass 3 limit:** at a junction where several chains meet and role
  continuity does not decide the walk, cycle roles follow the deterministic
  split. Roles are assigned per cycle before networks form, so a different
  split could give different roles and so a different fill; parity removes
  decomposition dependence only within a role-assigned network.
- **Shared positions fill together:** same-role cycles sharing an E7
  position form one parity network even when their node ids differ. An
  explicit outer nested inside another explicit outer and touching it
  becomes a hole of it, where today both fill.
- **Role-inference sample:** depth for blank or conflicting cycles uses
  `ring_contains_ring`'s single off-boundary sample, which can misjudge a
  crossing cycle (section 6). Touching cycles are the common case here; a
  touching, non-crossing pair is decided correctly by any off-boundary
  sample, so a wrong depth needs a precondition violation. Exact integer
  containment would need quantized geometry, which 3.4.1 forbids.
- **Refused relations:** world-winding relations, and lifted spans of one
  world or more, are refused and counted (`winding_relations`). The feature
  is absent from every relation-fed layer; the ocean path is unaffected.
  Which planet features fall here is not known: relations enclosing a pole
  are the candidates. Denmark and norway cannot show it, so the count on a
  planet build is the census, recorded as a follow-up in `notes/`.
  Winding closed ways are not refused (3.3).

## 4. Bricks

Each brick is one commit. `brokkr check` passes at every boundary. Measure
only after committing. The archive path for oracle gates comes from
`brokkr run elivagar-devkit -- archive --dataset denmark --variant
locations`, called `<archive>` below.

### Brick 0 - baselines (no code)

1. Pick the bench host first: it must register norway's `locations`
   variant (plantasjen and bygg do; dm6 registers only norway raw). Every
   measurement in this spec runs on that one host.
2. On a clean tree at the commit before brick 1, run
   `brokkr bench --iterations 3 tilegen --dataset denmark --variant
   locations` and `brokkr bench --iterations 3 tilegen --dataset norway
   --variant locations`, each twice.
3. Record the host, the baseline commit, all four UUIDs, the totals, the
   spread between each dataset's two runs, and `phase12_relation_tail_ns`
   (`brokkr sidecar <uuid> --counters`) in `reference/performance.md`.
   Norway has no stored row at the current layout.

### Brick 1 - overlay rules

Port `FillRule::EvenOdd` and `OverlayRule::Difference` from i_overlay 9.2.0
into `geometry/overlay/port/`. The source is the cargo registry copy of
i_overlay 9.2.0, since `research/iOverlay` is absent. Add `boolean::even_odd_segments_into` (mod-2
cancellation before noding) and `boolean::difference_into`. There are no
callers yet.

Gates:

- `brokkr check`.
- New differential tests against `i_overlay` for EvenOdd and Difference on
  the existing oracle fixtures. Add one fixture for each of:
  - the four-path lens;
  - a same-direction coincident segment pair, comparing
    `even_odd_segments_into` (cancelled before noding) against i_overlay on
    the uncancelled set, which proves the pre-noding cancellation is
    output-neutral;
  - a collapsed annulus.
- Output neutrality: `brokkr run --with elivagar elivagar-devkit -- tilegen
  --dataset denmark --variant locations`, then `brokkr run elivagar-corpus --
  check --dataset denmark --variant locations` exits 0.

### Brick 2 - mask handoff

`quantize_pinned_into` takes per-ring masks. `emit_polygon_feature` passes
its mask, and `fill_pin_keys_from_mask` is deleted. Relations temporarily
build masks from the existing 1e12 test; brick 4 removes that adapter.

This is expected to be byte-neutral. Downstream `PinSet` is keyed by base
coordinate, so the only behaviour that disappears is a key match between two
Mercator points that round together at 1e12 without being one vertex.

Gates:

- `brokkr check`.
- The corpus gate pair from brick 1, exit 0.

### Brick 3 - identity at intake and the shared lift

1. Way index endpoint refs; `MemberWay` holds E7, refs and `MemberRole`.
2. `lift.rs` with the integer rule.
3. The way path switches to E7 offsets and the E7 canonical anchor.
4. The relation assembler still projects at entry and runs the old
   algorithm.

This is expected to be byte-neutral on denmark, which has no
antimeridian-crossing way, no seam line for `canonical_seam_line` to rotate,
and no exact-tie edge. The E7 anchor changes the anchor index of many
rings, but only a seam-crossing ring's lift depends on it (3.3).

Gates:

- `brokkr check`.
- The corpus gate pair, exit 0. A non-zero exit is investigated, never
  blessed, in this brick.
- New unit tests:
  - `way_lift_tie_does_not_wrap` (E7 delta exactly 1_800_000_000);
  - `crossing_closed_way_identical_for_every_start_and_reversal` (extends
    the existing `crossing_closed_line_emits_identical_records_for_every_start`);
  - `winding_closed_way_puts_discontinuity_at_canonical_start` (a winding
    ring with its bbox inside the base world still reaches
    `canonical_seam_line`);
  - `way_index_round_trips_endpoint_refs`.
- After committing, build the brick 3 comparand on the clean tree, so
  brick 4 gate 6 can resolve it: `brokkr run --with elivagar
  elivagar-devkit -- tilegen --dataset denmark --variant locations`. devkit
  names it `denmark-locations-<brick-3 commit>.pmtiles` from its
  provenance commit.
- After committing, one `brokkr bench --iterations 3 tilegen --dataset
  norway --variant locations` run, recording the phase12 IO delta from the
  way-index refs (`brokkr sidecar <uuid> --human`) against brick 0.

### Brick 4 - the assembly rewrite (intended output change)

Sections 3.2 to 3.6 in full: the `geometry/multipolygon/` module, the new
`FeatureGeometry::Area`, `emit_normalized_pyramid`, base-coordinate pins,
the new counters, and every deletion in 3.6. Tests are rewritten as integer
fixtures inside one z14 tile, per the AGENTS.md test-geometry rule.

Required tests, each named:

- `articulation_triangles_independent_of_member_order` (defect 1, every
  permutation of the six members);
- `four_path_lenses_fill_by_parity` (defect 2);
- `bridge_between_triangles_keeps_both`;
- `theta_keeps_two_smallest_chains_whatever_the_segmentation`;
- `duplicate_endpoint_ids_with_different_e7_fall_to_salvage`;
- `duplicate_node_closure_closes_by_e7_salvage`;
- `explicit_outer_with_blank_closing_member_survives`;
- `touching_hole_survives_ring_rotation_and_reversal` and
  `hole_with_all_vertices_on_shell_uses_edge_interiors` (kept, ported);
- `collapsed_annulus_cancels_both_directions_of_nesting` (the plus-or-minus
  one E7 inset, explicit outer with blank inner and the reverse);
- `inner_annulus_island_covered_by_second_inner_stays_empty`;
- `network_with_two_holes_assigns_each_to_its_host`;
- `articulation_island_and_blank_hole_get_their_roles`;
- `pass3_prefers_role_continuity_at_junctions`: an outer chain and an
  inner chain each meeting a blank-closed junction, with mixed-role
  contracted chains; asserts the exact cycle split and the filled region
  for every member order;
- `parallel_chains_with_equal_e7_order_by_id` (pass-1 key totality);
- `theta_with_pendant_tail_reaches_even_fixed_point`;
- `duplicate_member_with_conflicting_roles_is_order_independent` (one
  closed way listed as outer and as inner inside a larger shell, both
  orders);
- `seam_hole_disjoint_from_shell_stays_a_hole` (shell over the seam, hole
  wholly east of it in a separate lift group; explicit and blank inner);
- `inner_straddling_two_outer_regions_stays_a_hole`;
- `coincident_corner_different_ids_share_a_network`;
- `composed_component_is_nonzero_fixed_point`;
- `unrepresentable_relation_is_refused_and_counted`;
- `winding_relation_is_refused_and_counted`;
- `seam_relation_identical_for_every_member_order_rotation_and_reversal`;
- `relation_world_copies_translate_pins_exactly`;
- `relation_pins_keep_seam_sides_distinct` (one occurrence at lon -180 and
  one at lon +180 pin nothing);
- `salvage_is_counted_at_every_discard_site` (extended to
  `duplicate_members`, `winding_relations` and
  `unrepresentable_relations`).

The tests that pin removed behaviour are deleted:

- `test_quantize_consistency` and `test_quantize_distinct` (they test the
  1e9 key);
- the 1e12 boundary tests `relation_shared_vertex_keys_quantization_*`;
- `relation_pins_survive_world_translation`, replaced by the copy
  translation test above.

Gates, in order:

1. `brokkr check`.
2. Build: `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset
   denmark --variant locations`.
3. `brokkr run elivagar -- verify <archive>`, zero errors.
4. From `scripts/validate/`: `node earcut-oracle.mjs <archive> all` exits 0,
   and `node ring-cap-census.mjs <archive> all` reports 0 over the cap.
5. `brokkr run elivagar-corpus -- check --dataset denmark --variant
   locations` is expected to exit 1. Adjudicate the leaves it names on the
   corpus diff. Every changed tile must be in a layer the shortbread
   relation matching can feed. Derive that list from
   `crates/lib/src/shortbread/` before adjudicating rather than from
   memory; a change in any other layer is a bug. Each change must be
   explained by one of the design rules:
   - label or `way_area` movement from dequantized components (3.5);
   - components merged by parity, or split at articulation points (3.4.2);
   - defect 1 or 2 fixed (3.2, 3.4.2);
   - a ring newly closed, or newly left open, by exact-E7 or blank-role
     salvage (3.2 passes 2 and 3);
   - a collapsed annulus cancelled (3.4.3);
   - a hole moved to another host, or kept as a hole of several hosts, by
     region containment (3.4.3);
   - a role changed by the duplicate-member policy (3.1) or by shared-
     position networks (3.7);
   - a relation refused and counted (3.4.2, 3.3).

   Anything else is a bug.
6. Run `brokkr run elivagar-corpus -- regress --dataset denmark --variant
   locations --against-commit <brick-3 commit> --against-variant locations
   --overlay data/scratch/relation-overlay` (without `--against-variant`
   the comparand resolves as raw). Rank the pairs with `node
   overlay-rank.mjs data/scratch/relation-overlay` from `scripts/validate/`
   and take the five largest by fill-area change. Eyeball them in MapLibre,
   together with the fixtures below, each with its expected outcome:
   - a denmark relation with a hole touching its shell: the hole stays a
     hole;
   - a relation with an island inside a hole: the island stays filled;
   - two touching outer shells of one relation: nothing fills between
     them.
   Pick the concrete relation ids from the regress report before the
   render, and record them in the commit message.
7. Bless inside the landing commit: `brokkr run elivagar-corpus -- bless
   --dataset denmark --variant locations --rotate`.
8. Norway, the relation-heavy dataset: `brokkr run --with elivagar
   elivagar-devkit -- tilegen --dataset norway --variant locations`, then
   `brokkr run elivagar -- verify` on that archive (zero errors) and the
   earcut oracle with `all` (exit 0).

Performance, after committing:

- `brokkr bench --iterations 3 tilegen --dataset denmark --variant
  locations` and the same for norway, on the brick 0 host. Compare against
  brick 0 with `brokkr results --compare`.
- Accepted cost, the keep/revert bound: each total no more than 5% above
  brick 0. The documented best-of-3 noise band is about 5%
  (`reference/performance.md` reading rules), so a tighter bound for
  denmark would be unreadable; norway, being relation-heavy, is the
  dataset that carries the verdict. Brick 0's recorded spread is read
  alongside: a delta inside that spread passes. The new overlay per network
  and per host is paid only per relation, bbox-prefiltered (3.4.3), and the
  pyramid's NonZero pass is no longer repeated for them.
- Repeat rule: a delta within 2 points of the bound on either side reruns
  both brick 0 and brick 4 once more, and the verdict is read on the
  repeat pair alone.
- Outside the bound, first bench the brick 2 and brick 3 commits the same
  way to locate the regression. Revert the brick that introduced it (brick
  4, or brick 3 for way-index IO, or brick 2), and profile with `brokkr
  bench --hotpath tilegen --dataset norway --variant locations` before
  another attempt.
- Record the numbers in `reference/performance.md` against the commit hash.

### Brick 5 - documents

Bundle this brick into the brick 4 commit. Do not land it separately: these
are markdown-only changes.

- `reference/coordinates.md`:
  - replace the relation paragraph and the vertex-identity table row;
  - replace the 1e12 lookup paragraph and the "separate path" sentence;
  - describe the lift rule, the E7, node-id and base-coordinate identities,
    the stated limits, and the refusals;
  - carry full context in the text itself: nothing from `.plans/` or
    `notes/` (the scout inventory, the stale tree copy, this spec) is cited
    there.
- AGENTS.md module list: `geometry/multipolygon/` replaces `multipolygon.rs`.
- AGENTS.md research sentence: `research/iOverlay/` is absent; say the
  overlay port's reference source is the cargo registry copy of i_overlay
  9.2.0.
- CHANGELOG.md: relation assembly by node identity and parity; the new
  counters (`duplicate_members`, `winding_relations`,
  `unrepresentable_relations`); the redefined `unclosed_chains`; refused
  world-winding relations.
- Remove the three entries from `notes/structural.md` and
  `notes/consolidations.md`.
- Mention the follow-ups in section 6 in `notes/`, not here.

## 5. Stopping rule

- The rewrite stops at the relation assembly, the way path's antimeridian
  unwrap, the polygon pin handoff, and the two new overlay rules.
- These stay as they are:
  - line and point emission (`emit_line_feature`, `merc_to_tile_px`; see the
    lines-and-points-onto-integers entry);
  - the ocean path;
  - `ring_contains_ring`'s single-sample decision, moved unchanged;
  - the shape of the `area_sq_meters` formula;
  - boundary lines, which are still emitted per member way in phase12;
  - the injected pin protocol from pbfhogg.
- Crate-private only. There is no public API change: `geometry`, `emit` and
  `way_index` are crate-private.

## 6. Lateral findings (not built here)

- `area_sq_meters` uses the midpoint rule, which is not translation
  invariant and is badly biased on long near-vertical edges. A thin
  triangle can tend to about 1.73e14 m^2 as its true area tends to 0. This
  is a general accuracy defect in the area helper. The fix is a
  translation-invariant edge integral.
- `ring_contains_ring` can accept a crossing inner from its first
  off-boundary sample.
- `.plans/coordinate-integer/` is a stale full copy of the tree and produces
  false search hits (scout L1).
- The census of refused world-winding relations on a planet build
  (`winding_relations`), which no gate dataset can produce.
- `geometry/simplify.rs` closed-line simplification still starts from a
  Mercator `least_rotation`; the way-path half of the start-dependence
  entry stays open.

## 7. Excluded, not deferred

Periodic fill for world-winding relations, and for zero-winding relations
wider than one world, is a separate capability: resolve on periodic
longitude, then cut at one common seam. This spec refuses those relations
and counts them; 3.7 states what the refusal looks like in the output.

## 8. Review dispositions

Two reviews (R1, R2) were consolidated into the sections above. Overlaps
were merged: cross-world hole alignment (R1 B1, R2 1) into 3.3 and 3.4.1 to
3.4.5; way-path winding (R1 B6 second half, R2 6) into 3.3; performance
noise (R1 S7, R2 7) into brick 0 and brick 4; vertex ordering and identity
(R1 B2, R1 minor on closed-member interior vertices, R2 3) into 3.2 and
3.3. Every other finding is folded where it names.

Rejected, in whole or in part:

- R1 B6, the factual premise that "Antarctica's coastline and land
  relations wind the world". Unverified, and the coastline is not a
  relation input at all: it reaches tiles through the ocean shapefiles,
  which never call relation assembly. The finding's demand stands and is
  folded (3.7 names the output of a refusal and leaves the casualty list to
  a planet census), but the spec does not assert Antarctica as a casualty.
- R1 S5's suggested fix, exact integer containment through the ported
  Difference for role inference. Rejected because it needs quantized
  geometry, and two inputs that quantize identically can need opposite
  roles (3.4.1). The alternative the finding offers, justifying the sample,
  is taken in 3.7.
- R1 minor on 3.4.2's pre-noding cancellation being redundant: accepted as
  a fact, but the step is kept as an optimization and its neutrality is
  proven by the differential test rather than removed.
- R1 S8's suggestion that raw 8 bytes might suit better: rejected for
  absolute zigzag varints, which are 5 bytes for current ids. Its demand
  to pick one and state the size is folded.
