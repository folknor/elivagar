# Typed coordinate spaces - implementation spec

Written against `reference/technical-implementation-spec.md`. Spawned from
`notes/structural.md`, entry "Type the coordinate spaces". Binding contract
for the spaces: `reference/coordinates.md`. Survey input: the scout
inventory `.plans/scout-str010.md` (verified where cited below). The design
was argued with a codex partner over three exchanges
(`.plans/spar-str010-prompt.md`, `-reply1.md`, `-reply2.md`) to consensus.

The scout and spar files sit under the hidden `.plans/` directory and may not
travel with the repo; every fact this spec relies on from them is restated in
section 2.

`notes/rendering-fix-log.md`, which the contract names as the geometry
failure ledger, was removed from the working tree; it is recoverable with
`git show 9012f8f^:notes/rendering-fix-log.md`, and
`reference/rendering-postmortem.md` is the durable record of which fixes
superseded it. No logged approach is re-proposed here: this change is
output-neutral by construction and is gated as such.

## 1. Goal

Make it a compile error to pass geometry or a rectangle of one coordinate
space where another belongs, on the integer polygon path (what the types
enforce and what the audited raw boundaries must still get right is stated
in 4.1; the mixing guarantee is argued from the API shape, not demonstrated
by a compile-fail test, see brick 2 step 8):

- base space (MVT extent units at the grid zoom `G`: OSM polygons `G = 14`,
  ocean low pass `G = 7`, high pass `G = 14`),
- zoom space (base rescaled to one cell's zoom),
- tile-local space (zoom minus the cell's tile origin),

including mixing a z7 base value with a z14 one. Give the `fits i32`
premises recorded at `PyramidZooms` (grid at most z14, in-range cell
indices, representable input coordinates) a home in types. On the float
side, make `Point` and the float rectangle say what they are and collapse
the two float rects into one.

Hard constraint: every emitted tile payload byte is unchanged. No corpus
rotation, `OCEAN_POLICY_VERSION` stays at 10.

## 2. Survey (HEAD 394cbf3)

Integer side, all crate-private (`lib.rs` exports none of it):

- `IntRect` (`geometry/poly/space.rs`) is the one rect for every space. A
  second `IntRect` lives in `geometry/overlay/port/point.rs` for the port's
  splitter; it stays untouched.
- `Polygon<St>` (`poly/polygon.rs`, states `Draft`, `Normalized`,
  `Fragment`, `Extracted`) is space-blind. Raw constructors that put
  coordinates under a type: `PolygonBuilder`, `PinnedPolygonBuilder`,
  `Polygon::copy_from_view`, `from_clipped_outer`/`push_clipped_hole`, `copy_verbatim`
  (`Fragment` to `Fragment` through `copy_from_view`), `compact` (mutable
  ring callback), `retag_empty` and `into_fragments` (retag whole batches;
  `retag_empty`'s emptiness is a debug assertion only), test-only
  `from_legacy`. On `Polygon<Extracted>`, all `pub(in crate::geometry)` so
  the overlay port reaches them from outside `poly`: `from_extracted_outer`,
  `append_bound_holes`, `reserve_holes`, `push_bound_hole`, and
  `compact_bound` (mutable ring callback over a whole batch, dead shapes
  recycled).
- The boolean wrappers reuse the caller's output allocation:
  `begin_output` recycles `out`'s polygons and `retag_empty`s the empty
  `Vec<Polygon<Normalized>>` into the `Vec<Polygon<Extracted>>` the port
  fills; `finish_output` turns each extracted polygon into a normalized one
  through `Polygon::clean`.
- `PolygonView` (open trait; impls for `Polygon<St>`, `OceanSource`, test
  `Vec<Contour>`) is how the pyramid, `intersect_rect_into` and
  `copy_from_view` accept input.
- Grid zoom travels as bare `u8` through `quantize_polygon`,
  `quantize_polygon_into`, `quantize_polygon_pinned_into`,
  `check_representable`, `base_scale`, `grid_shift`,
  `buffered_range_rect_base`, `buffered_cell_rect_base`,
  `cell_tile_size_base`, `tile_cover`, `is_full_buffered_cell`
  (`pyramid.rs`), `tile_count_for_base_rect` (`emit.rs`),
  `OceanPassGrid { max_zoom }`, `OceanPassGrid::scale_for`,
  `data_bounds_rect`, `push_quantized_pieces`, and the shapefile collapse
  callback `quantize_polygon(outer, &[], grid_zoom)` (`ocean/emit.rs`) plus
  its z14 twin in `ocean/shapefile.rs` tests. The scale `1 << (G + 12)` is
  spelled twice (`base_scale`, `scale_for`).
- `PyramidZooms { grid, top, bottom }` validates ordering only.
- Zoom space: `rescale` (shift from `grid_shift(grid, cell.z)`),
  `buffered_tile_rect(tx, ty)` implemented as
  `buffered_cell_rect_base(0, PyramidCell { z: 0, tx, ty })`, used as the
  ring-cap rect; `thin_window_runs` computes its window inline from
  `cell.tx * 4096`; `PyramidScratch::source_pins_z` (zoom) has the same type
  as `PyramidParams::pins` (base). `collect_source_pins_z` clears and
  rebuilds the projected set per fragment shape.
- Tile-local: `encode.rs` `encode_tile_shape` subtracts `tile_origin` via
  `localize_contour` into `IntEmitScratch::tile_points: Vec<(i32, i32)>`;
  `emit_full_tile` writes the buffered square directly; the sink
  (`PyramidSink`) receives `PyramidCell`, command words and
  `PyramidEmitKind` (`FullFill` selects ocean's reserved feature id).
- `grid_shift(grid, z)` already `assert!`s `z <= grid` (release builds
  too). `shift_round(v, s)` computes `1 << (s - 1)` and is only reached
  with `s > 0`: both `rescale` and `rescale_shape` branch on `shift == 0`
  first.
- Ocean: `OceanPass::grid_zoom()` (7 or 14) chosen at run time in
  `process_ocean_shapefile_inner`. Its callers: tilegen through
  `process_ocean_shapefile_checked` (captures hashes and compares them with
  the key resolved before phase12, before any record is parsed), `ocean-build`
  through `process_ocean_shapefile_with_hashes` (captures them for the key),
  and the test-only `process_ocean_shapefile` (no hashes). The inner
  function returns early, before opening the shapefile, when the band is
  empty. `ocean_band_tile` returns true for `z > max_zoom` before any rect
  arithmetic; `OceanSource { Draft, Normalized }`;
  `union_pieces` flattens every piece's rings in stored order and winding
  through `normalize_contours_into` (arbitrary contour iterator);
  `OceanBand { low, high: OceanPassGrid }` with `grid(pass)`,
  `computed_owns`, `artifact_tile_rect`, `pass_owns_root_range`. Three
  distinct rounding policies: ownership snaps inward (`merc_ceil` min,
  `merc_floor` max, inverted rect possible for narrow extents and kept
  inverted), the data clip rect `data_bounds_rect` snaps outward, the
  record prefilter rounds to nearest and clamps to `[0, scale]`. Assembly
  asks `computed_owns(z, tx, ty)` for archive tile addresses that no cover
  or `children` call minted.
- `RingCapError { rect: IntRect, contours }` escapes into `PipelineError`
  (`pipeline/error.rs`) as diagnostic data.

Float side:

- `Point` (`geometry/projection.rs`) is documented "Mercator [0,1]".
  `project_e7` yields x in [0,1] for in-range e7 and y within about 7.1e-9
  of [0,1] (latitude clamp); an out-of-range longitude e7 the reader forwards
  yields x outside [0,1], which point emission wraps. `from_epsg3857` yields
  ocean points in [-1, 2] (reader-checked). `unwrap_antimeridian_path`, the
  shift loop in `emit.rs` and relation unwrapping produce unbounded x.
- `MercBbox` and `ClipRect` (`geometry/clip.rs`, one production user:
  `ClipRect::for_tile` in `emit_line_feature`) are two float rects for one
  space. `tiles::buffered_line_bbox` has its own `next_down()` arithmetic.

Tests touching the footprint (scout section 11, verified by grep): the
`space.rs`, `pyramid.rs`, `simplify.rs`, `boolean.rs`, `clip_rect.rs`,
`ocean/band.rs`, `ocean/emit.rs` test modules, `geometry_tests.rs` ClipRect
tests, `emit/tests.rs`. Fixtures build `IntRect` literals, call
`buffered_cell_rect_base` with grids 0, 1, 2, 8, quantize at grids 2 and 7,
and `pyramid.rs`'s `collect_direct` is an independent oracle that rescales
and normalizes once per zoom and then clips per tile (shares zoom geometry
across tiles on purpose).

## 3. Candidate shapes and the decision

**A. The item's literal newtypes** (`BaseShape`, `ZoomShape`, `TileShape`,
`BaseRect`, `ZoomRect { z }`, runtime `Grid { maxz }`). Rejected: a
newtype around `Polygon<St>` must either become generic over the state
anyway or drop the states the ring-role landing just added, and z7 versus
z14 is caught only by a runtime check. It would win only if production had
to exchange zoom geometry between independent callers; none does (the only
such user is the test oracle).

**B. Space parameter with the grid in the type.** Chosen, with zoom space
confined (below).

**C. Space parameter without the grid** (`Base`, `Zoom`, `Tile`, runtime
grid field). Rejected: leaves the "maxz travels beside each shape" half of
the item open; a base rect computed on one grid still type-checks against a
shape of the other.

**D. Cell-relative coordinates through descent.** Rejected: `shift_round`
rounds ties away from zero, which is not translation invariant (on
`Base<14>` at z7, tx 1, base x 524224 rounds globally to 4096 and
localizes to 0; relative -64 rounds to -1). It could be made equivalent
only by re-deriving tie direction from the global sign and re-proving the
overlay snap under translation, and it buys no guarantee B lacks.

Zoom-space sub-decision. A free `Zoom` marker loses the cell: a zoom
polygon from cell z7 tx 1 handed to its z8 child tx 2 localizes x 4200 to
-3992 and can be discarded by the child's ring-cap rect. A `ZoomRect { z }`
still allows the wrong tile at one zoom. A lifetime brand does not prove
uniqueness without a closure-scoped generativity API. Chosen: **zoom space
has no exported type**; it exists only inside one exported function,
`poly::cell::emit_cell`, whose inputs are a validated cell and base
fragments and whose output is command words through the sink. The guarantee
is the single entry point; wrong-frame use inside `cell.rs` is not claimed
to be a compile error.

Tile-local: **T2**. `localize` is the one zoom-to-tile step, inside
`cell.rs`, writing the existing point and range buffers for the MVT
encoder. A `Polygon<Tile, _>` is not built: the tile-local representation
is what the "typed tile-local geometry" item (separate TODO) redesigns.

Float side: **F2**. One `Point`, documented honestly; `ClipRect` folded into
`MercBbox`; a y-only debug assertion in `project_e7`. Rejected F1 (a
wrapped `Merc` versus `UnwrappedMerc` split): no consumer requires wrapped
input, and a wrap-by-modulo type would change what closed-way unwrapping and
relation joining see (`project_e7` at +180 degrees gives x = 1, wrapping
gives 0). Rejected an x assertion: it would reject out-of-range longitudes
that point emission wraps today. Rejected F3 (leave all of it to the lines
and points item): `MercBbox`, `Point`'s contract and the projection
boundary survive that item.

## 4. Target

### 4.1 Space tags and witnesses (`poly/polygon.rs`)

Module layout: the tags, `Space` and its minting live in a new module
`poly/frame/mod.rs` whose only child modules are `frame/grid.rs` (4.2) and
`frame/cell.rs` (4.4). Private items of a module are visible to its
descendants and to nothing else, so `Space::new` is a private associated
function of `frame` and Rust visibility alone guarantees that only `frame`,
`grid` and `cell` can mint a witness. No source-grep test is needed.
`polygon.rs` imports the types from `frame`.

```rust
// poly/frame/mod.rs
pub(in crate::geometry) trait SpaceTag: sealed::Sealed + Copy {}
#[derive(Clone, Copy)]
pub(crate) struct Base<const G: u8>;            // impl SpaceTag
#[derive(Clone, Copy)]
pub(in crate::geometry) struct Unplaced;        // impl SpaceTag, see below
pub(crate) struct Space<Sp>(PhantomData<Sp>);   // private field
impl<Sp> Clone for Space<Sp> { .. }             // manual, no Sp: Copy bound
impl<Sp> Copy for Space<Sp> {}
impl<Sp> Space<Sp> { fn new() -> Self { .. } }  // private to frame

// poly/polygon.rs
pub(crate) struct Polygon<Sp, St> { rings: Vec<Contour>, _p: PhantomData<(Sp, St)> }
pub(crate) struct Rect<Sp> { min_x: i32, min_y: i32, max_x: i32, max_y: i32, _s: PhantomData<Sp> }
pub(crate) struct PinSet<Sp> { points: FxHashSet<(i32, i32)>, _s: PhantomData<Sp> }
```

- `Space<Sp>` is the witness every raw constructor requires: builders
  (`PolygonBuilder::new(space, pool, hint)`, same for the pinned builder),
  `from_clipped_outer`, `Rect::new(space, ..)`. Space-preserving code
  obtains it from its input: `Polygon::space()`, `Rect::space()`.
  Introducing a tag from nothing is possible only in `frame`:
  `Grid<G>::space()` (`grid.rs`, for `Base<G>`) and the cell frame
  (`cell.rs`, for its private `Zoom`).
- What the types enforce and what they do not. The tag certifies the
  space a value was *declared* in, not that its coordinates belong there.
  A raw builder holding a `Space<Base<14>>` will accept numbers computed on
  the z7 grid, and it will accept coordinates outside the overlay interval.
  So the raw boundaries are audited, not type-checked. They are listed
  here exhaustively, and each one validates what it writes:
  - the quantizers in `grid.rs` (`quantize_*`): coordinates come from
    `Grid::<G>::SCALE` and `check_representable`, so they are in the
    overlay interval on that grid;
  - `cell.rs` (`rescale`, pin projection, `localize`): it derives
    coordinates from a `Base<G>` input through the frame's shift;
  - `from_clipped_outer`/`push_clipped_hole` (`clip_rect.rs` fast clip):
    the vertices are input vertices or crossings on the input's own
    `Rect<Sp>`, and the witness comes from the input;
  - the overlay port (`Unplaced`, below): it emits points of its input in
    the port's own snapped arithmetic, and the wrapper attaches the input's
    witness;
  - `test_support::fixture(space, raw)`: tests only.
  `PolygonBuilder::new` and `PinnedPolygonBuilder::new` are restricted to
  `pub(in crate::geometry::poly)`, and an audit of brick 2 confirms that
  the list above is complete. Everything downstream of these boundaries
  is enforced by the types: no function moves a value between `Base<7>`,
  `Base<14>` and `Zoom` except `cell.rs` `rescale`.
- The overlay port's extraction output is `Polygon<Unplaced, Extracted>`.
  `Unplaced` is a tag without a witness. `from_extracted_outer`,
  `append_bound_holes`, `reserve_holes`, `push_bound_hole` and
  `compact_bound` keep their signatures and their
  `pub(in crate::geometry)` visibility, and they exist only on
  `Polygon<Unplaced, Extracted>`. A value carrying `Unplaced` cannot reach
  any pyramid or encode API, because those APIs all take `Base<G>` or
  `Zoom`. The only way out is
  `Polygon::<Sp, Normalized>::clean(space: Space<Sp>, raw, pool, keep)`.
  The boolean wrapper calls it in `finish_output` with the witness of its
  input view, so the witness is attached exactly where today's
  `Extracted` to `Normalized` step happens. Ring ownership (one outer plus
  its bound holes per polygon), ring order and pool recycling
  (`recycle_shapes`) are unchanged. Keeping the port on a `Polygon` type,
  instead of a separate untagged `RawExtraction` storage, keeps
  `begin_output`'s allocation reuse: the empty normalized batch is
  `retag_empty`d to `Vec<Polygon<Unplaced, Extracted>>` exactly as today.
- `Rect<Sp>` fields are private with `min_x()` etc. accessors; `bbox`,
  `split_rect`, intersection with another `Rect<Sp>` return `Rect<Sp>`.
- `PolygonView<Sp>` is sealed and implemented only for `Polygon<Sp, St>` and
  `OceanSource<G>` (for `Sp = Base<G>`). `copy_from_view` returns
  `Polygon<Sp, Draft>` in the view's space. The test-only `Vec<Contour>`
  impl is removed; fixtures go through `test_support::fixture(space, raw)`.
- `retag_empty<SA, A, SB, B>(Vec<Polygon<SA, A>>) -> Vec<Polygon<SB, B>>`
  retags an empty batch only. It may change the space as well as the state,
  because `begin_output` retags `Sp` to `Unplaced` and the batch is empty,
  so no coordinates cross a space. Emptiness is checked with `assert!`
  instead of today's `debug_assert!`: one branch per batch take. This is a
  deliberate behaviour change in release builds. A nonempty batch used to
  be retagged silently in release builds, and now it panics. Output bytes
  do not change, because no correct caller passes a nonempty batch.
  `into_fragments` keeps `Sp`. `into_fragments` and `retag_empty` rely on
  in-place `collect` reuse, and today that is checked only by a pointer
  `debug_assert_eq!`. Add a `const` assertion that
  `size_of`/`align_of` of `Polygon<SA, A>` and `Polygon<SB, B>` agree. It
  holds trivially while both tags are `PhantomData`.
- `compact` stays `pub(super)` in `polygon.rs`. `compact_bound` stays
  `pub(in crate::geometry)` on `Polygon<Unplaced, Extracted>`. Both ring
  callbacks can only edit rings in place and never retag. `copy_verbatim`
  keeps `Sp` from its input, through `copy_from_view`.
- `PinSet<Sp>` has no raw insertion: `PinSet::extend_from_pinned(&Pinned<Sp,
  Draft>)` (the OSM handoff replacing `fill_base_pins`), `contains(IntPoint)`,
  `clear`, and inside `cell.rs` the fragment-scoped projection (4.4).
- `Pinned<'m, Sp, St>`, `PinnedRef<'a, Sp, St>` gain `Sp`.

### 4.2 The grid (`poly/frame/grid.rs`, new; absorbs base-space parts of `space.rs`)

```rust
#[derive(Clone, Copy)]
pub(crate) struct Grid<const G: u8>(()); // private field: only new() builds one
impl<const G: u8> Grid<G> {
    const VALID: () = assert!(G <= MAX_ZOOM);
    pub(crate) const fn new() -> Self { let () = Self::VALID; Self(()) }
    pub(crate) const SCALE: i64 = { let () = Self::VALID; 1 << (G as u32 + EXTENT_LOG2) };
    pub(crate) fn space(self) -> Space<Base<G>>;
    pub(crate) fn quantize_ocean(self, outer, inners) -> Option<Polygon<Base<G>, Draft>>;
    pub(crate) fn ocean_outer_collapses(self, outer: &[Point]) -> bool;
    pub(crate) fn quantize_into(self, outer, inners, pool) -> Result<Option<Polygon<Base<G>, Draft>>, Unrepresentable>;
    pub(crate) fn quantize_pinned_into<'m>(self, outer, inners, pin_test, pool, masks) -> Result<Option<Pinned<'m, Base<G>, Draft>>, Unrepresentable>;
    pub(crate) fn cell(self, z: u8, tx: u32, ty: u32) -> Option<Cell<G>>; // z <= G, tx, ty < 2^z
    pub(crate) fn cover(self, rect: Rect<Base<G>>, z: u8, margin_zoom_units: i32) -> CellRange<G>;
    pub(crate) fn buffered_rect(self, cell: Cell<G>) -> Rect<Base<G>>;
    pub(crate) fn buffered_range_rect(self, range: CellRange<G>) -> Rect<Base<G>>;
    pub(crate) fn tile_size(self, z: u8) -> i64;
    pub(crate) fn shift(self, z: u8) -> u8;
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Cell<const G: u8> { z: u8, tx: u32, ty: u32 } // private fields, accessors
```

Every `G` in this spec is a const parameter: `Cell<const G: u8>`,
`CellRange<const G: u8>`, `PyramidZooms<const G: u8>`,
`PyramidParams<'a, const G: u8>`, `PyramidScratch<const G: u8>`,
`FrontierItem<const G: u8>`, `Frame<const G: u8>`,
`OceanSource<const G: u8>`, `PassGrid<const G: u8>` and the generic
functions over them. Short forms such as `Cell<G>` below are uses, not
declarations.

- The bound has two halves. `Grid` has a private field, so `Grid::<20>`
  cannot be written, and `new()` is the only constructor. `SCALE`
  references `VALID`, so even a `Grid` value obtained by `Copy` triggers
  the post-monomorphization assertion on every path that uses its
  arithmetic. `Base<G>` itself is an unbounded unit type, but a
  `Space<Base<G>>` can be minted only through `Grid<G>::space()`, so no
  `Base<G>` value exists for an invalid `G`.
- Methods that still take a bare `z: u8` (`cover`, `tile_size`, `shift`,
  and `buffered_range_rect` through its range's zoom) all route through
  `shift`. `shift` keeps today's `grid_shift` `assert!(z <= G)`, which also
  fires in release builds, so `G - z` cannot underflow. That level is
  enough: every production caller passes a zoom from
  `PyramidZooms<G>` (checked `<= G`) or a `Cell<G>`. Returning `Option`
  would add a branch to the hottest descent arithmetic only to restate
  that check.

- `Cell<G>` is minted only by `Grid::cell` (checked), `Grid::cover` /
  `CellRange` iteration, and `Cell::children` (which exists only for
  `z < G`, returning `Option<[Cell<G>; 4]>`). It replaces `PyramidCell` on
  the grid side; the sink receives `(z, tx, ty)` through a plain
  `TileAddr { z, tx, ty }` (the existing `PyramidCell` renamed, carrying no
  grid), since everything past the sink addresses tiles by `TileId`.
- Quantization arithmetic (`coord_is_representable`, `quantize_coord`, ring
  fills, `Unrepresentable`) moves unchanged; `base_scale` and
  `OceanPassGrid::scale_for` are deleted for `Grid::<G>::SCALE`.
- `PyramidZooms<G> { top, bottom }`, constructor `new(Grid<G>, top, bottom)`
  checks `top <= bottom <= G`; the `G <= MAX_ZOOM` half is the const
  assertion. Its doc paragraph about the refused newtype is replaced by a
  statement of where each premise now lives: grid bound in `Grid::VALID`,
  cell indices in `Cell<G>`, coordinates in the checked quantizers.
- `space.rs` keeps the space-generic helpers (`shift_round`, `point_bbox`,
  `split_rect`, `Axis`) and the test-only `rescale_shape` for the oracle; it
  no longer mentions grids.

### 4.3 Pyramid (`poly/pyramid.rs`)

- `PyramidParams<'a, G> { grid: Grid<G>, zooms: PyramidZooms<G>, dp_tol,
  min_area, pins: Option<&'a PinSet<Base<G>>>, tile_filter: Option<&'a (dyn
  Fn(Cell<G>) -> bool + Sync)>, simplifier }`.
- `emit_shape_pyramid<G>`, `split_for_parallel<G>`,
  `emit_shape_pyramid_cell<G>` take `&impl PolygonView<Base<G>>` /
  `FrontierItem<G>`. Descent (`root_fragments`, `root_bisect`, `descend`,
  `is_full_buffered_cell`, `emit_full_subtree`, `children`) works on
  `Cell<G>`, `CellRange<G>`, `Rect<Base<G>>`, `Polygon<Base<G>, Fragment>`.
  Order of operations is unchanged line for line.
- `emit_cell` moves to `cell.rs`; `emit_normalized`, `enforce_ring_cap`,
  `partition_shape_to_ring_cap`, `emit_fragment` move with it.
- Batch pools: `PyramidScratch` keeps a base-batch pool
  (`Vec<Vec<Polygon<Base<G>, Fragment>>>`, generic scratch
  `PyramidScratch<G>`); zoom batches live in `CellScratch` (4.4); raw
  extraction storage is separate (4.5). Cleared raw contours and shells are
  shared through `ContourPool` as today.

### 4.4 Cell emission (`poly/frame/cell.rs`, new)

```rust
#[derive(Clone, Copy)] struct Zoom;           // private, impl SpaceTag
struct Frame<const G: u8> { grid: Grid<G>, cell: Cell<G>, shift: u8, origin: (i32, i32) }
pub(super) fn emit_cell<G>(
    cell: Cell<G>,
    frag: &[Polygon<Base<G>, Fragment>],
    params: &PyramidParams<'_, G>,
    scratch: &mut PyramidScratch<G>,
    sink: PyramidSink<'_>,
    stats: &mut PyramidStats,
) -> Result<(), RingCapError>
```

Inside, per fragment shape, in today's exact order (pyramid.rs `emit_cell`
at 394cbf3):

1. `build_edge_flags` on the base fragment with base-space strips from
   `grid.buffered_rect`'s tile size and `128 << shift` buffer (moved from
   `simplify.rs`, unchanged).
2. `rescale(Frame, PinnedRef<Base<G>, Fragment>) -> Pinned<Zoom, Draft>`;
   shift zero still copies rings and masks verbatim, unfiltered. That
   branch stays explicit and comes before any `shift_round` call, because
   `shift_round` computes `1 << (s - 1)` and is undefined at `s == 0`.
   `shift_round` gains `debug_assert!(s > 0)`.
3. DP or VW simplification (`simplify_pinned_*` become generic over `Sp`).
4. If `dp_tol > WINDOW_DP_TOL`: project source pins for **this fragment
   only** into a `PinSet<Zoom>` held in `CellScratch` and cleared before
   each fragment (a cell-wide set would pin a second fragment's vertex that
   rounds onto a first fragment's pin: at shift 2, (400, 8192) pinned and
   (401, 8192) unpinned both round to (100, 2048)); the projection keeps the
   same rescale cleanup (OR on collapse, pins dropped with dead rings).
   Then `thin_window_runs` with the rounded zoom window computed from the
   frame (`origin`, 4096, 128), deliberately different from step 1's base
   strips; the comments recording why move with it.
5. Convex admission, normalize, ring cap, localize and encode, as today.
   The ring-cap rect is `frame.buffered_rect()` (the zoom-space buffered
   tile rect, `tx * 4096 - 128 .. (tx + 1) * 4096 + 128`); the recursion
   passes the current half, never the frame rect, with `Area::ZERO` and
   low-half-first order. On error nothing of the failing batch is emitted
   (earlier fragments of the cell may already have been, as today); pending
   and partial pieces are recycled into `CellScratch`.
6. `localize` (the renamed `encode_tile_shape`/`append_translated_ring`,
   `Encodable` private to `cell.rs`) subtracts `frame.origin` and writes
   `tile_points`/`tile_ranges`, preserving closure, winding correction and
   ring order, then `mvt::encode_polygon_ranges`.

`emit_full_tile` stays in `encode.rs` as the direct tile-local synthesis,
called by `emit_full_subtree`, still `PyramidEmitKind::FullFill`.

`RingCapError` becomes `{ min_x, min_y, max_x, max_y: i32, contours }`,
documented as the indivisible rect in the cell's zoom coordinates,
diagnostic only. Display text unchanged.

### 4.5 Overlay wrappers (`poly/boolean.rs`, `poly/clip_rect.rs`, `geometry/overlay/`)

- The port's extraction output becomes `Polygon<Unplaced, Extracted>`
  (4.1). Its storage, the pool and the recycling are as today. The port
  signatures change only in the type name.
- `begin_output` and `finish_output` become generic over `Sp`.
  `finish_output` takes the input's `Space<Sp>` and calls
  `Polygon::clean(space, ..)`.
- `normalize_into<Sp>(scratch, Polygon<Sp, Draft>, min_area, &mut
  Vec<Polygon<Sp, Normalized>>)`, `intersect_rect_into<Sp>(scratch, &impl
  PolygonView<Sp>, Rect<Sp>, ..)`, `intersect_shapes_with_rect<Sp>` (fast
  clip; crossings computed exactly as now), and
  `normalize_pieces_into<Sp>(scratch, &[impl PolygonView<Sp>], ..)`
  replacing `normalize_contours_into` (flattens pieces in order, stored
  winding, as `union_pieces` does now) take the witness from their input and
  attach it to the cleaned output.
- Test-only `intersect_shapes_into` and `normalize` keep raw fixtures via
  `test_support`.

### 4.6 Ocean

- `ocean/plan.rs`: `OceanPass` dispatch helper
  `fn with_grid<R>(self, low: impl FnOnce(Grid<7>) -> R, high: impl
  FnOnce(Grid<14>) -> R) -> R`. The three wrappers keep their signatures.
  `process_ocean_shapefile_checked` serves tilegen,
  `process_ocean_shapefile_with_hashes` serves `ocean-build`, and the
  test-only `process_ocean_shapefile` serves tests. They all call
  `process_ocean_shapefile_inner`. The dispatch goes in the inner function
  and nowhere else. The inner function keeps its runtime prologue,
  unchanged and in today's order: the empty-band early return, the
  shapefile open, hash capture, the expected-hash comparison, and
  `advise_random`. The prologue never depends on `G`. Only then does it
  call `with_grid` once and run `process_pass::<G>`, which is the rest of
  today's body made generic. The hash comparison therefore still runs
  before any record is parsed. `PassWindow` stays runtime;
  `PyramidZooms::new(grid, pass.first_zoom(), window.last)` binds them.
- `OceanSource<G> { Draft(Polygon<Base<G>, Draft>), Normalized(..) }`,
  `ParsedOceanRecord<G>`, `OceanWorkKind<G>`, `push_quantized_pieces<G>`,
  `union_pieces<G>`. The collapse callback is `grid.ocean_outer_collapses`.
- `ocean/band.rs`: `PassGrid<G> { inner: Rect<Base<G>>, world:
  Rect<Base<G>> }` with three named constructors, none of which sorts
  endpoints: `PassGrid::inward(grid, bounds)` (ownership, `merc_ceil` /
  `merc_floor`), `data_clip_rect(grid, bounds)` (outward, today's
  `data_bounds_rect`), `prefilter_rect(grid, min, max)` (nearest, clamped).
  `OceanBand { low: PassGrid<7>, high: PassGrid<14> }`; `grid(pass)` is
  deleted; `computed_owns(z, tx, ty) -> bool`, `artifact_tile_rect(z) ->
  Option<TileRect>` and `pass_owns_root_range` match on
  `OceanPass::for_zoom(z)` internally and mint `Cell<G>` through
  `Grid::cell` (checked `z <= G`, indices in range) before any rect.
  `ocean_band_tile` becomes `PassGrid<G>::owns(cell: Cell<G>)`, keeping the
  world clamp, world-edge column rule and closed containment unchanged.
  Unminted addresses must get today's answers. In `computed_owns`, the
  `z > G` case returns `true` before minting, as `ocean_band_tile` does
  today. Out-of-range `tx`/`ty` at `z <= G` cannot come from production,
  because assembly asks only about addresses of tiles that exist. But
  today's arithmetic still yields some answer for them, and `Grid::cell`
  returning `None` must map to that same answer, not to an arbitrary
  default. A unit test written first against 394cbf3,
  `band_answers_for_unminted_addresses_are_unchanged`, pins today's
  `computed_owns` for `tx = 2^z`, `ty = 2^z` and `z = G + 1` on both
  passes, for the world, a regional, a sliver and an antimeridian-touching
  bound. The `None` mapping is then chosen to reproduce it.
  `artifact_tile_rect` takes no indices, so it mints nothing, and its
  existing `side` clamps stay. `pass_owns_root_range` iterates a
  `CellRange<G>` from `cover`, which mints only in-range cells.
- The `encode_attrs_bytes(&mut buf, &[], grid_zoom)` call passes the grid
  zoom as an attribute zoom with an empty attribute list; it becomes
  `encode_attrs_bytes(&mut buf, &[], G)`, output unchanged (the zoom only
  selects per-zoom attributes and the list is empty).

### 4.7 OSM polygons (`emit.rs`)

`const OSM_GRID: Grid<MAX_ZOOM> = Grid::new();` replaces
`OSM_POLYGON_MAX_Z` (the zoom-threshold comparisons use `MAX_ZOOM`).
`emit_polygon_feature` and `emit_multipolygon_feature` quantize through
`OSM_GRID`, fill `PinSet<Base<14>>` with `extend_from_pinned`, and
`tile_count_for_base_rect` becomes `OSM_GRID.cover(bbox, z, 128).count()`.
Scratch fields `base_pins` become `PinSet<Base<14>>`.

### 4.8 Float side

- `Point` doc: normalized Mercator, x west to east and y north to south,
  with x possibly outside [0, 1] (unwrapped antimeridian paths, their
  shifted copies, ocean shapefile points in [-1, 2]); only point emission
  wraps.
- `project_e7`: `debug_assert!((-1e-8..=1.0 + 1e-8).contains(&y))`. The
  slack is a named constant. `tiles::WORLD_EDGE_SLACK` is private to
  `tiles.rs` today, so it moves to `projection.rs` as
  `pub(crate) const WORLD_EDGE_SLACK` and `tiles.rs` imports it, with the
  value unchanged. No x assertion. The assertion cannot fire on any test
  input: `project_e7` clamps every `i32` latitude to
  `[LAT_E7_MIN, LAT_E7_MAX]` before the LUT lookup, so even e7 fixtures
  beyond +-90 degrees land inside the clamp.
- `ClipRect` deleted. `MercBbox::buffered_tile(tx, ty, z, buffer_fraction)`
  reproduces `ClipRect::for_tile` arithmetic expression for expression
  (`z_scale`, `inv_z = 1.0 / z_scale`, `x0 = tx * inv_z`, `buf =
  buffer_fraction * inv_z`); `clip.rs` takes `&MercBbox`.
  `buffered_line_bbox` keeps its own `next_down()` arithmetic.
- `reference/coordinates.md` rows "Normalized Mercator, wrapped/unwrapped"
  name `Point` with this contract; the final paragraph names
  `geometry/poly/frame/` (`grid.rs`, `cell.rs`).

## 5. Bricks

Each landing is one commit, `brokkr fmt` before it. `brokkr check` and
`elivagar verify` stay green at every boundary.

### Brick 0 - byte-equality instrument

`elivagar-corpus regress` gains `--raw-exact`: exit 0 only if every tile
address present in either archive is present in both and its stored blob is
byte-equal (`raw_equal` over every pair span, `apply_missing_span` counts
zero); exit 1 otherwise, naming the first differing and first missing tile.
Metadata, directory layout and provenance are not compared. Implemented in
`crates/corpus/src/gate/regress/engine.rs` on the existing pass-1 raw
comparison and run-span pairing (which keeps the world ocean artifact
tractable), with the flag in `crates/corpus/src/main.rs`; it skips the
canonical and detail passes. Documented in `reference/corpus.md` and
AGENTS.md's regress paragraph.

Calibration, recorded in the commit message (oracle discipline):

- (b) clears: two fresh denmark locations builds of the same commit,
  `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark
  --variant locations` twice (copy the first archive aside with `cp` to
  `data/scratch/a.pmtiles`), then
  `brokkr run elivagar-corpus -- regress --file data/scratch/a.pmtiles
  --against data/tilegen/denmark-locations-<commit>.pmtiles --raw-exact`
  exits 0.
- (a) fires: unit tests in the regress engine with a synthetic pair whose
  one blob differs by one byte, and one whose span is missing on one side;
  both exit 1 naming the tile. Plus the live check against an archive
  from before the last denmark corpus rotation. `f9a201d` bumped
  `OCEAN_POLICY_VERSION` to 10 and rotated `corpus/denmark/` (the latest
  rotation per `git log -- corpus/denmark`). `ccdfb6e` is the rotation
  before it, so its output differs from HEAD's. Obtain it with
  `brokkr run elivagar-devkit -- archive --dataset denmark --variant
  locations --commit ccdfb6e`, and if it is absent, build it with
  `brokkr run --with-commit ccdfb6e --with elivagar elivagar-devkit --
  tilegen --dataset denmark --variant locations`. Then
  `brokkr run elivagar-corpus -- regress --file data/scratch/a.pmtiles
  --against <that path> --raw-exact` must exit 1. Do not use 79a22ca: it is
  an output-neutral refactor and would be byte-equal to 394cbf3.
- (c) it measures the defect directly (stored bytes), null rate on a
  correct build is 0 by the determinism invariant in AGENTS.md (two builds
  of one commit are byte-identical).

Gate: `brokkr check`.

### Brick 1 - baselines (no code)

At 394cbf3 (current HEAD), from a clean tree:

1. `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark
   --variant locations` (archive lands at
   `data/tilegen/denmark-locations-394cbf3<...>.pmtiles`; `brokkr run
   elivagar-devkit -- archive --dataset denmark --variant locations
   --commit 394cbf3` prints the path).
2. World ocean baseline built at 394cbf3, not a copy of whatever artifact
   is active. Save the active artifact first:
   `cp data/ocean-tiles.pmtiles data/scratch/ocean-tiles-active.pmtiles`.
   Then run `brokkr run --with elivagar elivagar-devkit -- ocean-build`
   from the clean 394cbf3 tree, and
   `cp data/ocean-tiles.pmtiles data/scratch/ocean-tiles-394cbf3.pmtiles`.
   Confirm with `brokkr run elivagar -- inspect
   data/scratch/ocean-tiles-394cbf3.pmtiles` that its provenance names
   394cbf3 and the shapefile inputs of the host's default tilegen block.
   Record the wall time from `brokkr history --command run -n 1`. It is
   the ocean-build timing baseline (brick 2 performance).
3. Norway baseline, so that the slow first download is not inside a
   landing gate. If norway is not registered on the host, run
   `brokkr run elivagar-datasets -- download europe/norway`. Then run
   `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset norway
   --variant locations` from the clean 394cbf3 tree. The archive lands at
   `data/tilegen/norway-locations-394cbf3<...>.pmtiles`.
4. Bench baseline exists: `brokkr results f3b6804c` (394cbf3, plantasjen,
   11903.484 ms fastest of 3, peak RSS 2182396 KiB, alloc runs `47dc19a4`
   24.8 GB and `3404f6d6` 136651436 allocations). Repeat once to bound
   noise: `brokkr bench tilegen --dataset denmark --variant locations`.

### Brick 2 - the integer side (landing 1, full rewrite of the space plumbing)

Everything in 4.1 to 4.7 in one commit: it is one coherent change, and any
split leaves a half-typed pyramid whose interim API is thrown away.
Order of work inside the landing:

1. `frame/mod.rs` (`Space<Sp>`, `SpaceTag`, `Base<G>`, `Unplaced`);
   `polygon.rs`: `Sp` on `Polygon`, `Rect`, `PinSet`, `Pinned`,
   `PinnedRef`, sealed `PolygonView<Sp>`, witness-taking builders and
   constructors, empty-only `retag_empty` with the layout const assertion,
   the `Unplaced` extraction methods, witness-taking `clean`.
2. `frame/grid.rs` from `space.rs`; `Cell<G>`, `CellRange<G>`,
   `PyramidZooms<G>`.
3. `boolean.rs`, `clip_rect.rs`, overlay port type renames to
   `Polygon<Unplaced, Extracted>`.
4. `frame/cell.rs` from `pyramid.rs` `emit_cell` and its ring-cap and encode
   helpers, plus `build_edge_flags` and `thin_window_runs` from
   `simplify.rs`; `PyramidScratch<G>`, `CellScratch`.
5. `pyramid.rs` generic over `G`.
6. Ocean (`plan.rs`, `emit.rs`, `band.rs`, `shapefile.rs` test), OSM
   (`emit.rs`), `pipeline/error.rs` for `RingCapError`.
7. `geometry/mod.rs`: delete the stale `#[cfg(test)] mod int_ocean` and the
   `pyramid { RingCapError }` compatibility block (scout L7); callers name
   the owner.
8. Tests: every fixture builds through `test_support::fixture(space, raw)`
   with an explicit `Grid::<N>` (grids 0 to 8 used by tests are all valid
   const values); `collect_direct` stays an independent raw-fixture oracle
   using test-only `rescale_shape`; production rescale and pin-projection
   tests move into `cell.rs`'s test module; new unit tests:
   `grid_cell_refuses_out_of_range_indices_and_zooms`,
   `retag_empty_panics_on_nonempty_batch` (`#[should_panic]`),
   `source_pins_are_scoped_to_one_fragment` (the (400, 8192)/(401, 8192)
   case at shift 2), `pass_grid_inward_keeps_inverted_rect`, and
   `band_answers_for_unminted_addresses_are_unchanged` (4.6). That last
   test is written and run green at 394cbf3 before the rewrite starts.
   Compile-fail coverage: a `trybuild`-free doc test is not available on
   crate-private items, so the mixing guarantee is shown by the absence of
   any conversion API. Reviewers check three things: no function takes two
   `Base` parameters with independent `G`, the raw-boundary list in 4.1 is
   complete, and `Space::new` is private to `frame`. This is argued, not
   tested, and section 1 says so.
9. Doc comments: `space.rs`/`grid.rs` module docs, `PyramidZooms`,
   `OceanPassGrid` replacement, `reference/coordinates.md` implementation
   paragraph. CHANGELOG: one line under internal changes.

Gate order. `brokkr check` runs on the working tree. Every archive gate
runs only after the landing is committed. Archives are named from the
provenance commit, so a build from a dirty tree on top of 394cbf3 would be
filed under the baseline's own name. And the commit-resolved regress
current side defaults to HEAD. So the sequence is: commit, run the archive
gates and the benches, and on any failure fix and amend, or revert. The
same sequence applies to brick 3.

Gates, all required:

- `brokkr check`
- `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark
  --variant locations`, then `brokkr run elivagar-corpus -- check --dataset
  denmark --variant locations` exit 0, no rotation.
- `brokkr run elivagar-corpus -- regress --dataset denmark --variant
  locations --against-commit 394cbf3 --against-variant locations
  --raw-exact` exit 0 (whole extract, including the computed ocean band,
  lines and points). `--against-variant` defaults to `raw` independently of
  `--variant`, so it must be given.
- `brokkr run --with elivagar elivagar-devkit -- ocean-build`, then
  `brokkr run elivagar-corpus -- regress --file data/ocean-tiles.pmtiles
  --against data/scratch/ocean-tiles-394cbf3.pmtiles --raw-exact` exit 0
  (all low-pass union, high-pass, full-fill and ring-cap paths at world
  scale). `OCEAN_POLICY_VERSION` stays 10. `ocean-build` takes no output
  path: it overwrites `data/ocean-tiles.pmtiles`, the artifact the host's
  default tilegen block uses. Run the verify gate below on it first. If
  either gate fails, restore the active artifact immediately with
  `cp data/scratch/ocean-tiles-active.pmtiles data/ocean-tiles.pmtiles`
  before any other tilegen runs.
- `brokkr run elivagar -- verify <archive>` on the fresh denmark archive,
  zero errors, and with `--unique-payloads` on `data/ocean-tiles.pmtiles`.
- `node earcut-oracle.mjs <absolute archive path> all`, run from
  `scripts/validate/`, pass (0 over threshold, 0 misattached).
- Norway coverage for relation and coastal load that denmark lacks. The
  baseline comes from brick 1 step 3. Build the landing archive with
  `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset norway
  --variant locations`, then run `brokkr run elivagar-corpus -- regress
  --dataset norway --variant locations --against-commit 394cbf3
  --against-variant locations --raw-exact`, which must exit 0. If the
  brick 1 baseline is missing, rebuild it without checking out with
  `brokkr run --with-commit 394cbf3 --with elivagar elivagar-devkit --
  tilegen --dataset norway --variant locations`. `--with-commit` is a
  brokkr option and goes before the binary name.
- Performance (measured path; expected neutral, zero-sized tags; the risk
  is two monomorphized pyramids): after the commit,
  `brokkr bench tilegen --dataset denmark --variant locations` and
  `brokkr bench --alloc tilegen --dataset denmark --variant locations`.
  Keep/revert bound: fastest-of-3 wall within 5% of the 394cbf3 runs
  (f3b6804c and the brick 1 repeat), peak RSS within 5%, allocation count
  within 1%. The 1% bound is tight on purpose. The port keeps its
  `Polygon` storage and `begin_output`'s allocation reuse (4.1), and the
  per-fragment `PinSet<Zoom>` lives in reused `CellScratch`, so the design
  predicts no shift in allocation count. Any rise means some reuse was
  lost: fix it or revert before keeping. Record the numbers with host and
  commit in `reference/performance.md`.
- Ocean pyramid timing. The host's denmark tilegen is artifact-active, so
  the bench above runs the `Grid<7>` low pass and most of the computed
  ocean only inside the band. That bench is not evidence for the newly
  monomorphized ocean pyramid. No `ocean-build` bench is registered, so
  compare the gate's `ocean-build` wall time from `brokkr history` with the
  brick 1 baseline. This is advisory and not a keep/revert bound: a plain
  run has no iterations. A slowdown above 5% is investigated with a
  `--hotpath` tilegen run on a block without the artifact spec (add one to
  the host file if absent) before the landing is
  kept. Record both times in `reference/performance.md`.

No human visual check: output bytes are proven identical.

### Brick 3 - the float side (landing 2)

4.8 in one commit: `Point` doc, `project_e7` debug assertion,
`ClipRect` into `MercBbox::buffered_tile`, `clip.rs` and
`geometry_tests.rs` updated, `reference/coordinates.md` rows,
`WORLD_EDGE_SLACK` moved to `projection.rs`, and `emit_point_or_centroid`'s
unused `_bbox` dropped (section 7).

Gates, after the commit, in the order set out in brick 2: `brokkr check`;
fresh denmark locations tilegen, corpus check exit 0;
`brokkr run elivagar -- verify <archive>` on the fresh archive, zero errors;
and `brokkr run elivagar-corpus -- regress --dataset denmark --variant
locations --against-commit <brick 2 commit> --against-variant locations
--raw-exact` exit 0 (line clipping goes through the moved constructor).
No path changes materially. There is one constructor rename, plus the
removal of the unused `_bbox` computation on the point path, which only
drops work. The raw-exact gate confirms neutrality, so no bench is owed.

### Brick 4 - findings housekeeping (with brick 3)

Remove the "Type the coordinate spaces" entry from `notes/structural.md`.
Update the neighbouring "typed tile-local geometry" entry's stale sink
signature text to name `cell.rs` `localize` as the handoff it replaces.

## 6. Stopping rule

In scope: the integer polygon path's spaces, the grid, cells, ocean band
rects, the float `Point`/`MercBbox`/`ClipRect` contract.

Out of scope, separate TODOs: tile-local geometry types and the sink's
command-word payload (typed tile-local geometry item); float line and point
clipping and tile conversion (lines and points onto the integer pipeline
item); multipolygon assembly in integer space; the overlay port's own
`IntRect` and its internal arithmetic; `tiling.rs` zoom and `TileId` types
(standing decision in its module doc: zooms stay bare `u8`); the
`PyramidParams` per-zoom policy closures (consolidation item on geometry
policy).

## 7. Lateral findings carried

- `buffered_tile_rect` obtains zoom rects by pretending grid 0 (deleted by
  brick 2).
- `geometry/mod.rs` names a deleted `int_ocean` module (brick 2 step 7).
- `emit_point_or_centroid` takes an unused `_bbox: &MercBbox` that callers
  compute; drop it in brick 3.
- `tiles.rs` re-exports `RENDER_PX` from `polygon.rs`, which reads
  `tiles::grid::EXTENT`: a module cycle; not touched here.
- `into_fragments` and `retag_empty` depend on in-place `collect` reuse,
  checked only by a pointer `debug_assert_eq!`; brick 2 adds the layout
  const assertion (4.1).
- `shift_round` underflows at `s == 0`, which is guarded only by its
  callers; brick 2 keeps the guard explicit in `cell.rs` and adds a debug
  assertion (4.4 step 2).

## 8. Review dispositions

Two reviews were folded in. R1 is a severity-ranked list. R2 is a
five-item review. Every valid finding was folded into the sections above.
Overlapping findings were merged: R1 1 and R2 2 (the `Grid` unit-struct
bypass), and R1 4 and R2 4 (the extraction constructors). The following
were rejected or needed no change.

- R1 3, the grep test as a backstop: dropped entirely, not kept. The
  module layout makes `Space::new` private to `frame`, so visibility
  enforces the rule, and a grep would only add a hand-maintained list
  that can rot.
- R1 3, the alternative fix of a sealed `ZoomTag` that only `cell.rs`
  implements: not adopted. A sealed trait defined in `polygon.rs` cannot
  be implemented in `cell.rs` alone without the same sibling-visibility
  problem. The `frame/` parent module solves it directly.
- R2 4, its implied direction of keeping a separate untagged raw type and
  specifying its ownership API: replaced, not adopted. A separate storage
  would lose `begin_output`'s allocation reuse (the shift R1 16 worried
  about). The `Unplaced` tag removes the contradiction between 4.1 and 4.5
  with no new storage.
- R1 6, the fix of making the bare-`z` methods return `Option`:
  rejected. Today's `grid_shift` already `assert!`s in release builds, so
  the underflow the finding describes cannot happen. The finding's
  request to state the chosen level is folded into 4.2.
- R1 14, a possible y-assertion failure on out-of-range e7 fixtures:
  checked and cleared. `project_e7` clamps every `i32` latitude before
  projecting. The confirmation is recorded in 4.8.
- R1 18 (brick 3 no-bench) and R1 19 (brick 4 bundling): both confirm the
  spec as written. No change beyond rewording brick 3 to mention the
  `_bbox` drop.
