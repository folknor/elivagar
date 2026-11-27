# Ring role as a type: implementation specification

Written against `reference/technical-implementation-spec.md`. Spawned from
the "Make ring role a type" entry in `notes/structural.md`. Inventory input:
`.plans/scout-str012.md`, a transient scout note (verified where cited
below, not taken as a ruling; never promote the citation into anything
durable). Design chosen in a spar with a codex partner (three exchanges plus
a confirmation round); the rejected shapes and why are recorded below.
Revised after two reviews (R1, R2); the findings folded in and the ones
rejected are listed in section 8.

## 1. The problem as it stands at HEAD 79a22ca

The item's premise is partly stale and partly exact.

Stale: the slot-0 promotion bugs it was filed for were fixed in d561180
(policy v6). Every compaction site now applies "the outer dies, the whole
shape dies".

Exact: that rule, and "slot 0 is the outer, positive shoelace is the outer",
are still positional conventions on plain aliases
(`geometry/overlay/mod.rs`: `Contour = Vec<IntPoint>`, `Shape = Vec<Contour>`,
`Shapes = Vec<Shape>`), kept by hand at each site:

- `poly/ring.rs`: `clean_shape_in_place` (`read == 0`), `clean_shapes_in_place`
  (`first().is_some_and(len >= 3)`), `orient_ring(ring, outer: bool)`,
  `PinnedRingMut::orient(outer: bool)`.
- `poly/space.rs`: `quantize_polygon`, `quantize_polygon_into`,
  `quantize_polygon_pinned_into` (first ring `outer: true`),
  `rescale_shape`, `rescale_shape_pinned_into` (`i == 0`; at shift zero it
  copies the shape and its masks verbatim, unfiltered). `shape_bbox` and
  `shapes_bbox` return `Option`.
- `poly/simplify.rs`: `simplify_shape_dp` (`read == 0`), `simplify_shape_vw`
  (ring 0 first), both taking `pins: Option<&mut PinnedRings>` with a real
  `None` path; `simplify_contour_{dp,vw}_in_place(.., outer: bool, ..)`,
  `thin_window_runs`.
- `poly/clip_rect.rs::clip_shape_rect_fast` (`shape[0]`, `shape[1..]`,
  `component[0]`). With one surviving outer it attaches every surviving hole
  directly, with no containment probe and no fallback; only with several
  outers does it probe each hole's first vertex and return false for a hole
  inside no outer.
- `poly/encode.rs::encode_tile_shape` (`i == 0` passed as `clockwise: bool`;
  it skips contours under 3 points one by one, so it is the one site that
  does not enforce outer-first: a dead slot 0 with a live slot 1 would encode
  the hole as the polygon's first ring). `localize_contour` only translates,
  so any contour of 3 or more points without a closing duplicate yields at
  least 4 closed points; no upstream producer emits a dead slot 0, so the
  hole promotion is latent, not live.
- `poly/boolean.rs::normalize_into` (`shape[0]` singleton fast path; a dead
  cleaned singleton is recycled, not dropped). Test-only
  `intersect_shapes_into` (shape-vs-shape) serves the simplifier property
  tests.
- `poly/pyramid.rs`: `is_full_buffered_cell` (`frag[0][0]`), `emit_cell`
  (`shape_z[0]`), ring-cap partition (`shape.len()` as ring count),
  `emit_normalized` (pre-scan `any(len > MAX_FEATURE_RINGS)` choosing the
  plain or capped path), one `frag_pool: Vec<Shapes>` serving fragment,
  normalized and capped batches alike through `take_shapes`/`return_shapes`.
- `overlay/port/extract.rs`: `JoinHoles for Vec<IntShape>` reads `self[0]`
  and appends holes; `simplify_bound_shape(s)` applies its own outer-collapse
  compaction. The rule is live inside the port, not only at its boundary.
- `ocean/emit.rs`: `ParsedOceanRecord::pieces: Vec<Shape>` mixes in-bounds
  quantized pieces with `intersect_rect_into` output (`push_quantized_pieces`);
  `union_pieces` concatenates every piece's contours into one soup
  (`soup.append(&mut piece)`), so piece 2..n's outers sit in non-zero slots
  carrying positive winding, and returns its input verbatim at one piece or
  fewer; `OceanWorkKind::Cell(PyramidCell, Shapes)` carries frontier
  fragments to `emit_ocean_piece`.
- Pins: `PinnedRings` holds one `Vec<bool>` per ring index-parallel to the
  shape; `PinnedRing::new` checks lengths only, so a mask attached to a
  different ring, or a different polygon, of the same length is undetected.
  `PyramidScratch` keeps `edge_flags` (built from the fragment) and `flags_z`
  (built from `shape_z`) side by side, and the edge-flag buffer is reused for
  a second purpose in `collect_source_pins_z` (filled from a coordinate-set
  membership test, projected through the pinned rescale, read back as a
  coordinate set) and a third in `thin_window_runs` (fresh masks in rounded
  coordinates). Swapping the two buffers compiles and passes every length
  check whenever ring counts match.

Three semantic states share one type today, and the precondition of each
consumer lives in comments:

- Pre-normalization ("draft"): quantize output and the rescaled, simplified
  `shape_z` in `emit_cell`. Ring slots mean "came from the outer"; orientation
  is forced where the shoelace has a sign; simplicity is not guaranteed; the
  OSM path deliberately keeps a zero-shoelace self-crossing outer (ccdfb6e) for
  NonZero normalization to resolve in its original traversal order.
- Normalized: overlay output after the adapter's cleanup in `boolean.rs`,
  including the unchanged-singleton path. Not "simple rings": the oracle
  fixture `OWNER_OUTER` (`overlay/mod.rs` tests) visits `(-3, 4)` twice
  because the extractor walks a touching pocket as part of the outer, and the
  point-for-point differential oracle requires that output.
- Descent fragment: `root_fragments` normalizes first, then bisects; the fast
  clip can return an outer and a hole sharing a segment of the cut line, and
  that result feeds the next cut. Weaker than normalized, stronger than draft.

Draft is the weakest of the three: every normalized polygon and every
fragment satisfies the draft premise, so copying either into a draft is a
weakening and sound; the reverse directions are not.

The union soup is none of the three: it is a contour stream whose roles the
overlay re-derives geometrically, and its winding must reach the overlay
unchanged.

`multipolygon.rs` has the float analogue: `pub type Polygon = (Vec<Point>,
Vec<Vec<Point>>)` and `type RingGroups<'a>` a 3-tuple of same-typed Vecs
(outer, inner, unclassified are swappable).

Naming: positive shoelace is called `Positive`/counter-clockwise in
`geometry/polygon.rs`, `clockwise` in `encode.rs`, `CounterClockwise` in the
overlay options, "CW on screen" in `multipolygon.rs`. `ring_role(area)`
returns an orientation, not a role.

## 2. Candidate shapes and the choice

A. Owned struct `Polygon { outer: Contour, holes: Vec<Contour> }` everywhere,
including the port. Makes the outer visible in the layout and saves a ring
list allocation for singletons. Rejected: the pools recycle interchangeable
contour buffers, and a struct with two differently-owned parts splits the
pool; every compactor gets a special case for the outer; nothing it enforces
is not enforced equally by B's private field.

B. Private-field container over the current storage, role-aware read API,
construction and editing only through an outer-first builder and an in-place
compactor. CHOSEN, extended with state markers (below). Keeps the pooled
`Vec<Vec<IntPoint>>` storage whose reuse the e2284ec de-churn landing paid
for (`reference/performance.md`); the E3 record is against expanding
rect-clip pooling, not for this layout, and this spec neither expands nor
shrinks pooling (one batch pool stays one batch pool, section 3.4).

C. Flat storage `{ points: Vec<IntPoint>, rings: Vec<Range<u32>> }`. Rejected
for this item: as proposed it still has a slot-0 convention plus range
invariants. The flat arena is worth building when it replaces nested storage
across extraction and descent with an explicit outer contour id; that is the
overlay-representation entry in `notes/performance.md` (nine representations
of one boundary), a separate TODO. B's private storage is what makes that
later swap local to one module.

D. Keep the aliases, replace `outer: bool` with an enum, add one free
`compact_shape`. Rejected: slot 0 stays reachable by index everywhere,
construction and encoding are not covered, and the item's complaint is
unchanged.

State variants considered inside B:
- One unmarked type: the descent and encoder preconditions stay comments.
  Rejected.
- Separate unrelated structs per state: triplicated accessors and pool
  plumbing. Rejected.
- Two states (draft, normalized), the original position: wrong, because
  descent fragments are neither (fast-clip output with a shared cut segment
  is not overlay-certified, yet must not be re-normalized by retag).
- CHOSEN: one generic container `Polygon<St>` with three zero-sized markers
  `Draft`, `Normalized`, `Fragment`, and constructors per state.

Pin pairing variants:
- Pair by ordinal at the call site, masks as free scratch (the spar's first
  position): keeps the cross-polygon confusion of section 1 compilable.
  Rejected.
- Masks owned by the polygon: every polygon carries a mask vector even on the
  unpinned OSM and ocean-quantize paths, and the pool would recycle two
  storage kinds. Rejected.
- CHOSEN: masks stay in scratch buffers, but their contents are readable and
  editable only through a pairing value minted at the moment the masks are
  filled for one polygon (section 3.1), so a buffer filled for one polygon
  cannot be read against another.

The item's `<S>` coordinate-space parameter is the subject of "Type the
coordinate spaces" in `notes/structural.md`, a separate TODO; it adds a
second parameter to `Polygon<St>` later. The tile-local typed handoff past
the encoder belongs to "Typed tile-local geometry instead of MVT command
streams"; integer relation assembly to "Assemble OSM multipolygons in integer
space". All three are excluded, not deferred.

## 3. Target artifacts

### 3.1 `crates/lib/src/geometry/poly/polygon.rs` (new module, `pub(crate)`)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingRole { Outer, Hole }
impl RingRole {
    pub(crate) const fn orientation(self) -> RingOrientation; // Outer -> Positive
}

pub(crate) struct Draft;       // built by quantize/rescale, edited by simplify
pub(crate) struct Normalized;  // minted only in boolean.rs after cleanup
pub(crate) struct Fragment;    // descent input, minted only in clip/descent

pub(crate) struct Polygon<St> {
    rings: Vec<Contour>,        // rings[0] is the outer; private
    _state: PhantomData<St>,
}

impl<St> Polygon<St> {
    pub(crate) fn outer(&self) -> &Contour;
    pub(crate) fn holes(&self) -> &[Contour];
    pub(crate) fn rings(&self) -> impl Iterator<Item = (RingRole, &Contour)>;
    pub(crate) fn ring_count(&self) -> usize;
    pub(crate) fn vertex_count(&self) -> usize; // computed, not cached
    pub(crate) fn bbox(&self) -> IntRect;       // computed, not cached; nonempty by construction
    pub(crate) fn into_storage(self) -> Vec<Contour>; // only route to the pool
}

impl Polygon<Draft> {
    // Verbatim copy of any state's rings into a pooled shell: no filter, no
    // orientation. Sound because Draft is the weakest state (section 1).
    // Module-private to poly; used by root normalization only.
    pub(super) fn copy_from_view(view: &impl PolygonView, pool: &mut ContourPool) -> Self;
}
impl Polygon<Fragment> {
    // Contained-rect tier of `intersect_shapes_with_rect`.
    pub(super) fn copy_verbatim(&self, pool: &mut ContourPool) -> Self;
}
```

There is no empty `Polygon`: absence is `Option` or an empty collection.
There is no `&mut` slot access outside the module. Raw storage is reachable
only through `into_storage` and the read API. `bbox` and `vertex_count` are
computed on each call, as `shape_bbox` and `shapes_vertices` are today; no
field is added to the pooled storage.

`bbox` being infallible changes the call sites that match on `None` today:
`clip_rect.rs` (the bbox skip), `pyramid.rs` (`root_fragments` over the
normalized batch, the ring-cap test helper), `emit.rs` (`shape_bbox(shape_base)?`
becomes the `Option<Polygon<Draft>>` the caller already holds),
`ocean/emit.rs::push_quantized_pieces` (`is_some_and` becomes a plain
containment test), `boolean.rs` and `space.rs` tests (`expect` dropped). A
batch-level `batch_bbox(&[Polygon<St>]) -> Option<IntRect>` keeps `Option`,
since a batch may be empty.

`ring_role` in `geometry/polygon.rs` is renamed `ring_orientation`; its
callers (`tile_detail`, `mlt`, `diag`, `multipolygon`, `ocean/shapefile`,
tests) are renamed with it, behaviour unchanged.

Builders (draft producers). Two builders, because the unpinned paths
(`quantize_polygon`, `quantize_polygon_into`, OSM) have no masks and
`PinnedRingMut` has no maskless mode:

```rust
pub(crate) struct PolygonBuilder<'p> { pool: &'p mut ContourPool, shell: Vec<Contour> }
impl<'p> PolygonBuilder<'p> {
    pub(crate) fn new(pool: &'p mut ContourPool, ring_hint: usize) -> Self;
    // None when `fill` rejects the outer: the filled contour and the shell go
    // back to the pool. Holes cannot be pushed without an accepted outer:
    // success consumes the builder into a HoleBuilder.
    pub(crate) fn push_outer(self, fill: impl FnOnce(&mut Contour) -> bool)
        -> Option<HoleBuilder<'p>>;
}
pub(crate) struct HoleBuilder<'p> { /* same fields */ }
impl<'p> HoleBuilder<'p> {
    // A rejected hole's contour goes back to the pool; order of accepted
    // holes is push order.
    pub(crate) fn push_hole(&mut self, fill: impl FnOnce(&mut Contour) -> bool);
    pub(crate) fn finish(self) -> Polygon<Draft>; // recycles the unused suffix
}

pub(crate) struct PinnedPolygonBuilder<'p, 'm> { pool: &'p mut ContourPool, shell: Vec<Contour>, masks: &'m mut PinnedRings }
impl<'p, 'm> PinnedPolygonBuilder<'p, 'm> {
    pub(crate) fn new(pool: &'p mut ContourPool, masks: &'m mut PinnedRings, ring_hint: usize) -> Self;
    // None: contour and shell recycled, and the masks reserved for the
    // outer are truncated to zero rings.
    pub(crate) fn push_outer(self, fill: impl FnOnce(&mut PinnedRingMut<'_>) -> bool)
        -> Option<PinnedHoleBuilder<'p, 'm>>;
}
impl<'p, 'm> PinnedHoleBuilder<'p, 'm> {
    pub(crate) fn push_hole(&mut self, fill: impl FnOnce(&mut PinnedRingMut<'_>) -> bool);
    pub(crate) fn finish(self) -> Pinned<'m, Draft>;
}
```

Orientation is applied inside the builder after `fill` accepts, through
`should_reverse(signed_area_2x(ring), role.orientation())`, pins reversed with
points; zero shoelace keeps traversal (preserves the OSM bow-tie). The `fill`
closure carries the caller's existing survival predicate verbatim:
`ring_has_noncollinear_points` for OSM quantization, `ring_is_valid` for ocean
quantization and nonzero rescale. Identity copies are explicit operations,
not builder runs: the shift-zero branch of `rescale` (below) and
`Polygon<Fragment>::copy_verbatim`, so a zero-area ring is copied at shift
zero exactly as today and never re-filtered.

The builders build polygons only. A contour stream whose slots do not carry
roles (the ocean union soup) never passes through a builder: the builder
would orient piece 2..n's outers negative and NonZero Simplify would subtract
where today it unions. The soup goes through `normalize_contours_into`
(section 3.2).

Pins. The `PinnedRings` buffers stay scratch-resident, but their contents are
reachable only through two pairing values, minted at the moment the masks are
filled for one polygon:

```rust
pub(crate) struct Pinned<'m, St> { polygon: Polygon<St>, masks: &'m mut PinnedRings }
pub(crate) struct PinnedRef<'a, St> { polygon: &'a Polygon<St>, masks: &'a PinnedRings }

impl PinnedRings {
    // Fill one mask per ring of `polygon`, in ring ordinal order.
    pub(crate) fn fill_for<'a, St>(&'a mut self, polygon: &'a Polygon<St>,
        f: impl FnMut(RingRole, &Contour, &mut Vec<bool>)) -> PinnedRef<'a, St>;
}
impl<'m> Pinned<'m, Draft> {
    pub(crate) fn polygon(&self) -> &Polygon<Draft>;
    pub(crate) fn pinned_points(&self) -> impl Iterator<Item = IntPoint> + '_;
    pub(crate) fn unpin(self) -> Polygon<Draft>; // ends the mask borrow
}
```

Constructors: `fill_for`, the pinned builder's `finish`, `rescale`, and the
pinned compactor. Each `debug_assert`s the full per-ring length vector, not
only the ring count. `build_edge_flags` becomes a `fill_for` caller returning
`PinnedRef<'_, Fragment>`; `rescale` consumes that ref and writes a
`Pinned<'_, Draft>` into its output mask buffer. A mask buffer filled for one
polygon has no read path except the pairing returned by the fill, so the
`edge_flags`/`flags_z` swap of section 1 is a type error rather than a
length-checked runtime coincidence. Within a polygon, rings and masks are
walked in lockstep by ordinal (outer, then hole 0..n); `RingRole::Hole` alone
never selects a mask. The lifetimes stay as today: DP and VW consume input
masks on a simplifying pass and preserve them on their zero-threshold paths.

`collect_source_pins_z` becomes: `edge_flags.fill_for(fragment, membership in
the source coordinate set)` -> `rescale` into `flags_z` -> `pinned_points()`
collected into `source_pins_z` -> `unpin` and recycle. Its reuse of
`edge_flags` after the first pass is legal exactly because the first pass's
`PinnedRef` has been consumed by then; the borrow checker now states what the
comment states. `thin_window_runs` keeps building fresh masks in rounded
coordinates in a caller-provided buffer, internal to the call:
`thin_window_runs(Polygon<Draft>, cell, source_pins, mask_buf: &mut PinnedRings, pool) -> Option<Polygon<Draft>>`.

Rescale (fragment to draft, the descent's per-cell entry):

```rust
// Shift zero: verbatim copy of points and masks, unfiltered (today's
// copy_shape_into + copy_for_shape). Shift above zero: shift-round, dedup,
// ring_is_valid, orient by role, outer-dies compaction. Storage comes from
// the contour pool and returns to it through into_storage after the cell's
// encode or normalization consumes it, as today.
pub(super) fn rescale<'m>(src: PinnedRef<'_, Fragment>, shift: u8,
    pool: &mut ContourPool, out_masks: &'m mut PinnedRings) -> Option<Pinned<'m, Draft>>;
```

The unpinned `rescale_shape` (tests and helpers) takes `&impl PolygonView`
and returns `Option<Polygon<Draft>>` with the same shift-zero rule.

Compactors (draft editors), one per pinning mode:

```rust
impl Polygon<Draft> {
    // Stable in-place compaction. Outer rejected -> polygon consumed, all
    // storage recycled, None. Rejected holes recycled, order kept.
    pub(crate) fn compact(self, pool: &mut ContourPool,
        keep: impl FnMut(RingRole, &mut Contour) -> bool) -> Option<Self>;
}
impl<'m> Pinned<'m, Draft> {
    // Same rule; masks compacted in lockstep; on None the masks are
    // truncated to zero rings.
    pub(crate) fn compact(self, pool: &mut ContourPool,
        keep: impl FnMut(RingRole, &mut PinnedRingMut<'_>) -> bool) -> Option<Self>;
}
```

`simplify_shape_dp(.., None)` / `simplify_shape_vw(.., None)` map to the
unpinned compactor, the `Some` paths to the pinned one.

`pool` and the DP/VW workspaces are disjoint borrows (split
`IntEmitScratch` so `keep` can borrow `scratch.dp` / `scratch.vw` while the
compactor holds the recycler); extraction's compaction has the same split
between its contour pool and its collinear simplifier.

Batch retagging (section 3.4 uses it):

```rust
// The only state transition on batches. Reuses the allocation: the element
// types differ only in a zero-sized marker, and the in-place
// into_iter().map().collect() specialization keeps the buffer. std does not
// document that specialization as guaranteed, so a debug_assert checks the
// pointer and capacity are unchanged, and a unit test pins it.
pub(crate) fn into_fragments(batch: Vec<Polygon<Normalized>>) -> Vec<Polygon<Fragment>>;
// Module-private: empty shells only, any state to any state (debug_assert empty).
fn retag_empty<A, B>(shell: Vec<Polygon<A>>) -> Vec<Polygon<B>>;
```

Exact-overlay subject:

```rust
pub(crate) trait PolygonView { fn rings(&self) -> impl Iterator<Item = (RingRole, &Contour)>; }
impl<St> PolygonView for Polygon<St> { .. }
```

### 3.2 `poly/boolean.rs`

```rust
pub(crate) fn normalize_into(scratch, polygon: Polygon<Draft>, min_area, out: &mut Vec<Polygon<Normalized>>);
// Ocean union: a role-free contour stream, winding passed to the overlay
// unchanged. Not a polygon; never built through a builder.
pub(crate) fn normalize_contours_into(scratch, contours: impl Iterator<Item = &Contour>, min_area, out: &mut Vec<Polygon<Normalized>>);
pub(crate) fn intersect_rect_into(scratch, subject: &impl PolygonView, rect, min_area, out: &mut Vec<Polygon<Normalized>>);
#[cfg(test)] pub(super) fn intersect_shapes_into(scratch, subject: &impl PolygonView, clip: &impl PolygonView, out: &mut Vec<Polygon<Normalized>>);
```

`Normalized` is minted only here, after the adapter cleanup, on all three
paths: port singleton rebuild, unchanged singleton (port reports no rebuild;
the original storage is cleaned and published), multi-ring overlay. The
multi-ring path keeps recycling its input before the overlay runs (segment
upload has already copied the points). `clean_shape_in_place` /
`clean_shapes_in_place` become the private Normalized-minting compactor here,
same predicate (`ring_is_valid` and `Area::meets`). On the unchanged-singleton
path a cleaned polygon that dies returns its shell through `into_storage` to
the overlay pool, as `recycle_owned_shape` does today; no path drops storage.

### 3.3 Overlay port (`overlay/mod.rs`, `overlay/port/extract.rs`)

Extraction writes role-aware component storage directly: `JoinHoles` is
implemented over the typed component buffer (`outer()` for anchor segments,
ordered hole attachment), binding still runs on raw graph contours before
collinear cleanup, the destination is recycled before binding, and
`simplify_bound_shape(s)` calls the module's compaction rule with the port's
own survival predicate (len >= 3). The port hands boolean.rs unmarked
component storage through a `pub(in crate::geometry)` constructor that only
boolean.rs's cleanup turns into `Normalized`. The `Shape`/`Shapes`/`IntShape`/
`IntShapes` aliases are deleted. Differential oracle tests compare component
order, ring order, start vertex, direction and points through a read-only
projection (`rings()` collected), so equality with i_overlay stays
point-for-point.

### 3.4 Descent (`poly/pyramid.rs`, `poly/clip_rect.rs`)

- Batch transition `into_fragments` (3.1); no conversion back, and no route
  from `Draft` into descent.
- `emit_shape_pyramid(source: &impl PolygonView, ..)` and
  `root_fragments(source: &impl PolygonView, ..)`: the root copies the source
  into a pooled draft shell with `Polygon<Draft>::copy_from_view` (today's
  `take_shape` + `copy_shape_into`), hands it to `normalize_into` by value
  (which recycles it, and whose singleton fast path is unchanged), converts
  the normalized batch with `into_fragments` before the optional single-root
  boundary cut (the same allocation, as today's batch handoff), then bisects
  fragments only. Root normalization stays unconditional for every source
  state.
- `intersect_shapes_with_rect(scratch, &[Polygon<Fragment>], rect, out: &mut Vec<Polygon<Fragment>>)`:
  bbox skip; contained tier via `Polygon<Fragment>::copy_verbatim`; fast clip
  through a narrow `Fragment` finalizer that keeps today's two branches
  exactly: one surviving outer attaches every surviving hole directly, with
  no probe and no fallback; several outers nest each hole by the existing
  first-vertex probe, and a hole inside no outer returns false. Roles are
  oriented in both branches. Exact fallback via `intersect_rect_into` then
  `into_fragments`.
- Frontier: `pub(crate) struct FrontierItem { cell: PyramidCell, fragments: Vec<Polygon<Fragment>> }`
  with private fields, returned by `split_for_parallel` and consumed by
  `emit_shape_pyramid_cell`; handoff accounting and cross-scratch adoption
  preserved.
- `is_full_buffered_cell(&[Polygon<Fragment>], ..)` reads `outer()` and
  `holes().is_empty()`. `shapes_vertices` becomes a batch helper over
  `vertex_count`.
- One batch pool, as today: `batch_pool: Vec<Vec<Polygon<Fragment>>>` of
  empty shells. `take_batch::<St>()` pops a shell and `retag_empty`s it;
  `return_batch::<St>(batch)` recycles every polygon's storage through
  `into_storage`, then `retag_empty`s the shell back. Normalized, capped and
  fragment batches share it exactly as `frag_pool` is shared today; the
  existing debug-only outstanding counter covers all three, so frontier
  handoff balances as it does now.
- `emit_cell`: per fragment, `build_edge_flags` yields a `PinnedRef<Fragment>`;
  `rescale` yields a `Pinned<Draft>`; simplify compacts it; window thinning
  runs on the unpinned polygon; then the convex branch:

```rust
enum ConvexAdmission<'a> { Encode(Encodable<'a>), Discard, Normalize }
fn admit_convex(p: &Polygon<Draft>, min_area: Area) -> ConvexAdmission<'_>;
```

  evaluated only under the existing `dp_tol.get() > 0` gate at the site:
  convex singleton at or over the floor encodes, convex singleton below the
  floor is discarded, anything else normalizes. This keeps today's three
  outcomes distinct.
- Ring cap: `enforce_ring_cap` and `partition_shape_to_ring_cap` take and
  yield `Polygon<Normalized>` (exact Intersect at `Area::ZERO`, depth-first
  low-half-first order kept); encoder inputs are built only after the whole
  cell's partition succeeds; error drains unchanged. `emit_normalized` keeps
  its single batch pre-scan (`ring_count() > MAX_FEATURE_RINGS`) as the one
  cap check that chooses the plain or capped path; the encoder constructor
  does not repeat it (3.5).

### 3.5 Encoder (`poly/encode.rs`)

```rust
pub(super) struct Encodable<'a>(&'a [Contour]); // outer first, private
impl<'a> Encodable<'a> {
    // Infallible. debug_asserts ring_count <= MAX_FEATURE_RINGS; the cap is
    // enforced once, by emit_normalized's batch pre-scan and the ring-cap
    // partition, not here.
    pub(super) fn normalized(p: &'a Polygon<Normalized>) -> Self;
    // the convex constructor is private to admit_convex
}
pub(super) fn encode_tile_shape(shape: Encodable<'_>, tx, ty, scratch, sink);
```

`append_translated_ring(.., role: RingRole, ..)` replaces `clockwise: bool`.
The per-contour `len < 3` skip becomes a `debug_assert!(len >= 3)`: every `Encodable`
source keeps only rings of 3 or more points without a closing duplicate, and
translation cannot collapse a ring (section 1). The encoder still prepares
the outer first and, if it yields fewer than 4 closed points, emits nothing
and prepares no hole. Under the type invariant that branch is unreachable, so
it is output-neutral; it stays as the defensive guard that turns a broken
invariant into a dropped polygon instead of a promoted hole, at the cost of
one comparison. `emit_full_tile` stays the explicit rectangle path.

### 3.6 Ocean (`ocean/emit.rs`)

- `quantize_polygon` returns `Option<Polygon<Draft>>`.
- Pieces: `enum OceanSource { Draft(Polygon<Draft>), Normalized(Polygon<Normalized>) }`
  implementing `PolygonView` and `vertex_count`. `push_quantized_pieces`
  pushes in-bounds quantized pieces as `Draft` and bounds-clip output as
  `Normalized`; `ParsedOceanRecord::pieces` and the pass-level piece list are
  `Vec<OceanSource>`; `total_vertices` reads `vertex_count`.
- `union_pieces(Vec<OceanSource>) -> Vec<OceanSource>`: zero or one piece
  returns directly as today; otherwise it feeds `normalize_contours_into`
  with the pieces' contours in existing order (each piece's `rings()`, outer
  then holes, winding untouched) and wraps the output as `Normalized`. Its
  nonnegative-winding premise stays a documented precondition (no `Polygon`
  constructor claims it).
- `OceanWorkKind::Cell(FrontierItem)` replaces `Cell(PyramidCell, Shapes)`;
  `emit_ocean_piece` takes `&[OceanSource]` and calls `emit_shape_pyramid`
  with the source as `&impl PolygonView`. Root normalization stays
  unconditional (3.4).
- The scratch-reuse test builds its frontier with `split_for_parallel`
  (target one) instead of fabricating fragments from source rings.

### 3.7 OSM emission (`emit.rs`)

`IntEmitScratch`-side `shape_base: Shape` becomes `Option<Polygon<Draft>>`
built through the pooled unpinned builder (keeps the H6 per-feature reuse:
the storage returns to the pool via `into_storage` after emission).
`fill_base_pins` reads the base polygon's pins through a `PinnedRef` from
`fill_for`.

### 3.8 Relations (`multipolygon.rs` and consumers)

```rust
pub struct RelationPolygon { pub outer: Vec<Point>, pub holes: Vec<Vec<Point>> }
pub struct MultiPolygon { pub polygons: Box<[RelationPolygon]> }
struct MemberWaysByRole<'a> { outer: Vec<&'a [Point]>, inner: Vec<&'a [Point]>, unclassified: Vec<&'a [Point]> }
```

`pair_rings` returns `Vec<RelationPolygon>`. Orphan-inner reversal, start
normalization, deterministic sorting, zero-area behaviour unchanged.
Consumers updated by field name: `pipeline/relations.rs`, `relation_label_point`
and helpers, emit tests. `geometry/surface.rs` and `emit_multipolygon_feature`
keep `(outer, inners)` slice parameters (they are not containers). Ocean
shapefile callbacks keep their slice pair.

`geometry::polygon::group_rings` / `RingGroup` and `tile_detail` are untouched:
they classify foreign decoded streams with calibrated winding, and the corpus
hash and ring-grouping oracle depend on them.

## 4. Stopping rule

In scope: everything in section 3. Out of scope, by name: coordinate-space
type parameter, typed tile-local handoff past the encoder and the sort
payload, integer relation assembly, flat contour arena, any change to
survival predicates, area floors, simplification or ring-cap policy. The
teardown stops at `encode_tile_shape`'s MVT call on the output side, at
`BoolOverlay`/port extraction internals other than `JoinHoles` and
`simplify_bound_shape(s)` on the overlay side, and at `quantize_*` inputs
(float `&[Point]`) on the input side. Public library surface is unchanged
(`geometry`, `multipolygon` are crate-private; `tile_detail` untouched), so
no CHANGELOG breaking entry; one CHANGELOG line under Unreleased internal
changes is optional and not required.

## 5. Bricks

Each brick is one commit, kept or reverted on its gates; `brokkr check` and
`elivagar verify` stay green at every boundary. All bricks are
output-neutral: no corpus rotation, no `OCEAN_POLICY_VERSION` bump.

Output-neutral means canonical tile equality as the corpus digest defines it
(`reference/corpus.md`): the digest absorbs feature and multi-geometry
component ordering, so G-corpus cannot see a reordering of components. Ring
order, start vertex and direction inside the engine are pinned by the
differential oracle and the named unit tests, not by the corpus.

Gate commands referenced below:

- G-check: `brokkr check`
- G-build: `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark --variant locations`
- G-corpus (after G-build): `brokkr run elivagar-corpus -- check --dataset denmark --variant locations` (exit 0 required)
- G-path: `brokkr run elivagar-devkit -- archive --dataset denmark --variant locations` (prints ARCHIVE)
- G-verify: `brokkr run elivagar -- verify ARCHIVE` (exit 0)
- G-earcut: `node scripts/validate/earcut-oracle.mjs ARCHIVE all` (exit 0; run from the repo root with `scripts/validate/` dependencies installed)
- G-ringcap: `node scripts/validate/ring-cap-census.mjs ARCHIVE all` (0 over cap)
- G-golden: covered by G-check (`crates/lib/tests/ocean_policy_golden.rs`, digest unchanged at policy 10; a synthetic fixture, not the production ocean inputs)
- G-oracle: covered by G-check (`overlay/mod.rs` differential tests)
- G-computed: the denmark default block on plantasjen names the ocean
  artifact, so G-build computes only the boundary band from the shapefiles.
  Add a `[plantasjen.tilegen.computed]` block with the two shapefile specs
  and no artifact, build denmark locations with `--tilegen computed` at the
  brick and at its parent, and require `brokkr run elivagar-corpus -- regress`
  between the two to report no difference of any class (the corpus contract
  refuses this block, so regress is the comparison).
- G-norway: norway G-build at the brick and at its parent (default block),
  `regress` between them reporting no difference of any class, plus G-verify
  and G-earcut on the brick's archive. Norway carries the coastal and
  relation load denmark lacks (`reference/performance.md`: pick the gate
  dataset whose stress matches the claim).
- G-bench: `brokkr bench --iterations 3 tilegen --dataset denmark --variant locations`
  on a clean committed tree; wall and peak RSS are read from this timing run,
  never from the alloc run.
- G-alloc: `brokkr bench --iterations 3 --alloc tilegen --dataset denmark --variant locations`.

The ocean artifact build (`ocean-build`) is world-scale and is not rebuilt
per brick. Its code path is the same pyramid descent as G-computed with a
different emission window, so G-computed plus G-golden stand for it; that is
a stated gap, not a covered path.

Baseline (brick 0): no clean tilegen row exists at HEAD 79a22ca (latest clean
denmark locations rows on plantasjen: 7e16b1fe 10889.8 ms, 1ed748eb 10880.4
ms, best-of-3). Before brick 1, at 79a22ca on plantasjen: run G-bench and
G-alloc and record both UUIDs here; read `ocean_union_input_pieces` and the
ring-cap partition counters from `brokkr sidecar <uuid> --counters` of the
G-bench run and record whether denmark reaches `union_pieces` with more than
one piece and `enforce_ring_cap` at all (if either is zero, G-norway and
G-computed are the only end-to-end coverage of that path, and the named unit
tests carry it); build the G-computed and G-norway parent archives.

Keep/revert bound for bricks 3, 4 and 5 (the measured path): wall within +5%
of that baseline (the denmark noise band in `reference/performance.md`;
best-of-3), peak RSS within +5%, and in the alloc report total allocated
bytes and total allocation count summed over every function in the report
each within +5%. Whole-report totals are used deliberately: this spec moves
functions into `Polygon<St>` methods and new helpers, so any per-module or
top-N rule would let moved work drop out of the comparison. Over the bound:
revert the brick. After each of bricks 3, 4 and 5, commit, then run G-bench
and G-alloc and write the hash-anchored numbers into
`reference/performance.md`.

Bricks 1, 2 and 6 owe no bench. Bricks 1 and 6 rename or restructure off the
hot loop. Brick 2 does touch the measured path (relation assembly runs in
phase12), but replaces a tuple with a struct of the same fields, which is
layout-identical and adds no allocation; G-corpus exit 0 confirms neutrality.

### Brick 1: role vocabulary

- Add `RingRole` (in `geometry/polygon.rs` for now; brick 3 moves it to
  `poly/polygon.rs`), rename `ring_role` to `ring_orientation` at every caller.
- Replace every `outer: bool` (`orient_ring`, `PinnedRingMut::orient`,
  `simplify_contour_{dp,vw}_in_place`, `quantize_ring`, `quantize_ring_at`,
  `quantize_ring_pinned_at`) and `clockwise: bool` (`append_translated_ring`)
  with `RingRole`.
- Fix the naming comments: `multipolygon.rs` "CW on screen" lines and the
  `encode.rs` comment state "positive shoelace (renders clockwise in y-down
  tiles)".
- Gates: G-check, G-build, G-corpus, G-verify, G-earcut (the brick touches
  polygon encoding).

### Brick 2: relation containers

- Section 3.8. Gates: G-check (multipolygon and relation tests, label tests),
  G-build, G-corpus.

### Brick 3: `Polygon<Draft>` producers and editors

- Add `poly/polygon.rs` with `Polygon<St>`, `Draft`, the builders, the pin
  pairings, the compactors and `PolygonView` (section 3.1); move `RingRole`
  there.
- Convert producers and editors: quantize (3 functions), rescale (2),
  simplify DP/VW, `thin_window_runs`, `emit.rs` shape_base, ocean
  quantization, `collect_source_pins_z`, `build_edge_flags`.
- `boolean.rs`: `normalize_into` takes `Polygon<Draft>`; add
  `normalize_contours_into` and convert `union_pieces` to it in this brick,
  so the soup never passes through a builder. Outputs stay `Shapes` in this
  brick.
- Descent stays on `Shapes`. Interim bridges, all `pub(super)` in `poly` and
  deleted in brick 4: `PolygonView` for `Shape` (so ocean pieces and the
  pyramid entry accept either), a raw-fragment `fill_for` and `rescale` over
  `&Shape`, and an `encode_tile_shape` adapter over `&Polygon<Draft>` for the
  convex path.
- New named tests (in the module named):
  - `poly/polygon.rs`: `builder_rejected_outer_recycles_shell_and_yields_nothing`
    (both builders; the pinned one also asserts zero mask rings);
    `compact_rejected_outer_consumes_polygon` (both compactors);
    `compact_keeps_hole_order`; `pins_follow_ring_ordinal_not_length` (two
    holes of equal length with different masks, one hole removed by the
    compactor, assert the surviving hole keeps its own mask);
    `pinned_ref_lengths_checked_per_ring` (debug build: a mask vector with
    the right ring count but one ring's length wrong panics at `fill_for`);
    `zero_area_osm_bowtie_keeps_traversal_through_builder` (the
    `osm_quantization_preserves_zero_area_crossing_for_normalization`
    fixture, assert vertex order equal to input);
    `rescale_shift_zero_copies_verbatim` (a zero-area ring and its masks
    survive unfiltered).
  - `ocean/emit.rs`: the existing `union_pieces_*` tests stay unchanged and
    must pass; add `union_soup_keeps_piece_outer_winding` (two adjacent
    pieces, assert the second piece's outer reaches the overlay with positive
    winding and the union is one shape).
- Existing tests that index `[0]` / `[1..]` on converted types move to
  `outer()` / `holes()`.
- Gates: G-check (includes G-golden and G-oracle), G-build, G-corpus,
  G-verify, G-earcut, G-ringcap, G-computed, G-norway, then G-bench and
  G-alloc against the brick-0 bound.

### Brick 4: `Normalized` and `Fragment` through descent and the encoder

- `boolean.rs` per 3.2: outputs are `Vec<Polygon<Normalized>>`. The port
  still returns `Shapes`; boolean.rs wraps each cleaned component into
  `Polygon<Normalized>` through a module-private constructor that is deleted
  in brick 5.
- Descent, `FrontierItem`, the single typed batch pool with `into_fragments`
  and `retag_empty`, `ConvexAdmission`, ring cap, encoder (3.4, 3.5).
  `is_full_buffered_cell`, `shapes_vertices`, `shape_bbox`, `shapes_bbox`
  become methods or take typed slices.
- Ocean (3.6): `OceanSource`, `OceanWorkKind::Cell(FrontierItem)`.
- Delete the brick-3 interim bridges.
- New named tests:
  - `poly/polygon.rs`: `into_fragments_reuses_allocation` (pointer and
    capacity equal before and after).
  - `poly/clip_rect.rs`: `fast_clip_shared_cut_segment_hole_feeds_next_cut`
    (square with square hole cut through both; assert `clip_shape_rect_fast`
    returned true on the first cut, i.e. the fast path took it, that the
    fragment has one outer and one hole sharing the cut segment, and that a
    second cut equals the exact boolean of the original);
    `fast_clip_single_outer_attaches_holes_without_probe` (one outer, a hole
    whose first vertex lies on the outer's boundary after the cut; assert the
    fast path returns true with the hole attached, as today).
  - `poly/pyramid.rs`: `convex_admission_three_outcomes` (convex at floor
    encodes, convex below floor discards, concave normalizes);
    `encoder_outer_failure_emits_nothing`: a defensive test of the guard in
    3.5, on deliberately malformed input. It builds a `Polygon<Normalized>`
    through a `#[cfg(test)]` constructor that bypasses the type invariant
    (an outer of 3 points whose last repeats its first, so it passes the
    `len >= 3` debug assertion but translation yields only 3 closed points,
    plus a valid hole), and asserts no sink call. It tests the guard, not a production path; no production input
    reaches it.
  - The pending-recycle test is rewritten on genuine normalized fixtures,
    keeping its shell and contour pointer assertions.
- `test_support::assert_winding` takes `&Polygon<St>` and asserts via
  `rings()`.
- Gates: G-check (includes G-golden and G-oracle), G-build, G-corpus,
  G-verify, G-earcut, G-ringcap, G-computed, G-norway, then G-bench and
  G-alloc against the brick-0 bound.

### Brick 5: typed extraction, aliases deleted

- Port extraction writes typed component storage (3.3); `JoinHoles` over the
  typed buffer; `simplify_bound_shape(s)` through the module compaction rule.
- Delete the brick-4 wrapping constructor, `Shape`, `Shapes`, `IntShape`,
  `IntShapes`; `clean_shape(s)_in_place` folded into the boolean.rs minting
  compactor.
- Differential oracle tests compare through the read-only projection; the
  `OWNER_OUTER` repeated-vertex fixture must pass point-for-point unchanged
  (it is the guard that `Normalized` makes no simplicity promise).
- Gates: G-check (G-oracle and G-golden are the decisive ones here), G-build,
  G-corpus, G-verify, G-earcut, G-computed, then G-bench and G-alloc against
  the brick-0 bound.

### Brick 6: sweep

- The decisive check is structural and already compile-enforced: with the
  aliases deleted, no `Vec<Contour>` holding a polygon is reachable outside
  `poly/polygon.rs` and port graph internals; grep for `Vec<Contour>` and
  `Vec<Vec<IntPoint>>` under `crates/lib/src/geometry` and `crates/lib/src/ocean`
  and justify every hit as non-polygon storage.
- Then a textual sweep for positional role access the types cannot catch
  (index arithmetic on `holes()`, enumerate-and-compare idioms):
  `rg -n "\[0\]|\[1\.\.\]|\.first\(\)|\.get\(0\)|split_first|== 0|\.len\(\)" crates/lib/src/geometry/poly crates/lib/src/geometry/overlay crates/lib/src/ocean`
  and review each hit for ring-slot meaning; fix any remaining site.
- Reword the durable comments in `poly/pyramid.rs` that cite a spec brick by
  number ("Brick 8 (spec 3.3 contingency ...)" in `emit_cell`, "With Brick
  8's window thinning" in a test) so they carry their full context: the
  window thinning was added because hard window pins kept full-resolution
  coastline in every edge strip, measured as +34-38% coastal layer bytes on
  norway.
- Remove the "Make ring role a type" entry from `notes/structural.md`
  (rule: resolved entries are removed completely); update the neighbouring
  entries whose text names `Shape`/`Vec<Vec<IntPoint>>` to say
  `Polygon<St>` (coordinate spaces, typed tile-local geometry, integer
  relation assembly, and the PERF entries on descent copies, normalization
  topology and the overlay representation).
- Update `crates/lib/src/geometry/poly/mod.rs` module doc and the overlay
  port's shape-contract doc (`overlay/port/mod.rs`) to name the type rather
  than the slot convention.
- Gates: G-check, G-build, G-corpus.

## 6. Human check

None required: every brick is output-neutral and the corpus digest covers
every tile. If G-corpus, G-computed or G-norway ever reports a changed tile
in a brick, the brick is wrong; do not bless.

## 7. Survey cross-checks

- `reference/rendering-postmortem.md` (which points to the historical fix
  ledger): this spec changes no geometry decision; it re-proposes none of the
  logged approaches.
- E3 (reverted rect-clip pooling) is not re-proposed: no pool is added or
  widened. The one `frag_pool` becomes one typed-shell `batch_pool` serving
  the same three batch kinds; state changes on batches reuse the allocation
  (`into_fragments`, `retag_empty`), and G-alloc's whole-report totals are
  the guard that this holds.
- RAII pool ownership was declined in 2e0fbf2; this spec keeps debug-only
  accounting and adds no drop-based recycling (`into_storage` is explicit).

## 8. Review disposition

Two reviews (R1, R2) were consolidated; overlapping findings are merged.
Folded in:

- Interim ocean union through the builder would reverse piece outers (R1 B1,
  R2 2): `normalize_contours_into` lands in brick 3; the soup never meets a
  builder (3.1, 3.2, brick 3).
- Pin masks attachable to another polygon (R1 B2, R2 3): pairing values
  minted at fill, per-ring length asserts (3.1, section 2 pin variants); the
  `collect_source_pins_z` survey corrected to a coordinate-set projection
  (section 1, 3.1).
- Encoder outer-failure fixture is malformed input (R1 B3, R2 smaller):
  per-contour skip becomes a `debug_assert`; the test is kept but described as
  a defensive test on malformed input (3.5, brick 4).
- Pool design contradiction and handoff (R1 M1, R2 5): one typed-shell pool
  with allocation-reusing retags (3.1, 3.4, section 7).
- Brick 3 too large (R1 M2): split into Draft (brick 3) and
  Normalized/Fragment (brick 4), each benched.
- No-pins case (R1 M3): unpinned and pinned builders and compactors.
- Builder type errors (R1 M4): lifetimes, `Option` doc, mask release.
- Ocean typing (R1 M5, R2 1): `OceanSource` covers pieces from parse on,
  `OceanWorkKind::Cell(FrontierItem)`, root input widened to
  `&impl PolygonView` with `copy_from_view`; shift-zero fragment-to-draft
  copy specified in `rescale`.
- Fast-clip single-outer branch (R2 4): both branches pinned, tests assert
  the fast path ran.
- Bench definitions (R1 m1 alloc half, R2 5): `--iterations 3`, RSS from the
  timing run, whole-report alloc totals, no top-20 rule.
- Gate coverage (R1 m2, R2 6): G-computed, G-norway, brick-0 counter check,
  brick 1 gains verify and earcut, neutrality defined as canonical equality,
  the ocean-build gap stated.
- Brick 2 bench reasoning (R1 m3), sweep pattern (R1 m4), bbox/vertex_count
  computed and `None` call sites listed (R1 m5), dead singleton recycled
  (R1 m6), scout note marked transient (R1 m7), Brick 8 comments (R1
  lateral), single ring-cap check (R1 lateral), removed rendering fix log
  citation (R2 smaller).

Rejected:

- R1 m1, first half ("a +5% bound accepts a real 4% regression"): the bound
  is the documented denmark noise band in `reference/performance.md`, and
  best-of-3 deltas under ~5% are not resolvable there; a tighter bound would
  revert bricks on noise. The finding is true of every bound at that band and
  is not specific to this spec.
- R1 B3, the "drop the test" remedy, and its implication that the guard
  should go: the guard costs one comparison and is what keeps a future
  invariant break from promoting a hole to an outer, which is the defect
  class this item exists to remove. R2's alternative (keep it as a defensive
  test, labelled as malformed input) is adopted instead.
- R1 lateral, "the constructor result drives the ring-cap branch": the cap
  decision is all-or-nothing per cell (nothing encodes until the whole cell's
  partition succeeds), so a per-polygon `Result` cannot drive it without
  building every `Encodable` first. The batch pre-scan stays the one check
  and the constructor `debug_assert`s, which is the other option R1 offered.
