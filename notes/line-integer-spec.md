# Lines and points on the integer pipeline - implementation spec

Written against `reference/technical-implementation-spec.md`. Spawned from
`notes/structural.md` ("Move lines and points onto the integer pipeline") and
`notes/consolidations.md` ("Where does a Mercator coordinate land in tile
pixels?"). The scout inventory `.plans/scout-str014.md` was verified against
HEAD `782d47c` and its claims used where they held. Design chosen in a spar
with a codex partner (session `01a21f51-c5f6-70e2-a8c1-f77d21bc3b50`); the
corrections it landed are folded in below and marked as such where they
changed the design.

## Goal

One Mercator-to-integer conversion (quantize onto `Grid<MAX_ZOOM>`), one
per-zoom conversion (`shift_round`), one tile-local conversion (subtract the
origin), for every geometry kind. Delete the float Cohen-Sutherland clipper,
the float Douglas-Peucker with Mercator tolerances, `to_tile_coords_into`,
`merc_to_tile_px`, `merc_bbox_is_subpixel` and every float "one pixel".

The invariant this buys, stated exactly (the spar narrowed the item's
wording): **the same surviving source position, in the same world copy and
the same tile, encodes to the same integer pair in every layer and geometry
kind.** Pins, simplification, clipping and admission still decide whether a
vertex survives; computed centroids have their own positions; ocean's z7 grid
is its own grid. Today this fails at z < 14 because polygons double-round
(`round(v * 2^26)` then `shift_round`) and lines and points single-round
(`round((v * 2^z - t) * 4096)`).

Survey notes on the items: CON-012 cites `int_ocean::quantize_coord` (now
`quantize_coord` in `geometry/poly/frame/grid.rs`), and the test it cites
(`rescale_shape_s_gt_zero_within_one_of_direct_quantization`, `cell.rs`)
compares two polygon grids, not a line against a polygon. The +-1 claim is
nonetheless true by the arithmetic above. Nothing found argues against the
item.

## Shapes considered

- **A. Lines and points through the polygon pyramid** (clip by descent in
  base space, simplify per cell). Rejected: lines simplify the whole source
  per zoom before clipping (`reference/coordinates.md`, d894876), which keeps
  one simplified line across tiles; per-cell simplification makes it
  tile-dependent and breaks cross-tile continuity and the merger's joins. The
  pyramid is boolean-overlay machinery with ring semantics lines do not have.
- **B. Round every vertex to the zoom grid, then integer DP in zoom space,
  then clip in zoom space** (the polygon order: rescale, then simplify).
  Rejected: DP decides on already-rounded coordinates, an extra rounding
  stage before the keep decision, and it rounds all n vertices per zoom
  rather than the kept ones. It is the right shape only if the tolerance is
  meant to be defined on the final zoom lattice, which nothing requires.
- **C as first proposed: base DP, round kept vertices, clip in zoom space.**
  Rejected in the spar: clipping after rounding cannot tell an authored
  vertex on the buffer from one just outside that rounds onto it, and does
  not reproduce the polygon cut for the same base segment and rectangle
  (shift one, base endpoints `(-1,0)` and `(3,4)` across an even cut: the
  base cut crosses at relative y 1, rounding first puts the vertex on the
  cut at y 0).
- **D. Keep float DP and clip; only derive the final tile coordinate by
  quantize then `shift_round`.** Rejected: it delivers vertex identity for
  surviving source vertices but leaves the second geometry pipeline the item
  exists to delete.
- **Chosen: C with base-space clipping.** Quantize each world copy onto
  `Base<14>`; per zoom, exact integer segment-distance DP in base space at
  `16 << shift`; select tiles with an inclusive buffered cover; clip the
  simplified line in base space against `grid.buffered_rect(cell)` with
  exact Liang-Barsky parameters and the canonical crossing arithmetic; then
  `shift_round` each piece and subtract the origin. Points quantize, rescale
  and localize the same way, with tile ownership unchanged.

## Survey of the ground

Footprint (all under `crates/lib/src/`):

- `emit.rs`: `emit_line_feature`, `emit_projected_point`, the Node arm of
  `emit_match`, `canonical_seam_line`, `antimeridian_shifts_for_bbox`,
  `wrap_unit_x`, `polygon_z_start` (float, way polygons) beside
  `polygon_z_start_base` (integer, relations), `LineEmitScratch`,
  `PointEmitScratch`.
- `geometry/clip.rs`: float Cohen-Sutherland, sole production caller
  `emit_line_feature`.
- `geometry/simplify.rs`: float DP (`simplify_into_with_required`,
  `simplify_closed`, `find_farthest` with clamped segment distance, strict
  `>`), `simplify_tolerance`, `merc_bbox_is_subpixel`, `line_is_subpixel`
  (already integer, tile-local), `least_rotation` (float), `least_rotation_by`
  (generic; used by `poly/boolean.rs`, `multipolygon/lift.rs`,
  `multipolygon/region.rs`), `SIMPLIFY_PIXELS`, `MIN_LINE_EXTENT_SQ`.
- `geometry/tiles.rs`: `to_tile_coords_into`, `buffered_line_bbox`,
  `is_single_tile`, `tile_range`, `for_each_tile_in_bbox`, `clamp_tile`,
  `BUFFER_FRACTION`, float `EXTENT`, `merc_bbox` (also used by
  `multipolygon/region.rs`, `ocean/shapefile.rs`), test
  `float_and_integer_tile_buffers_agree`.
- `geometry/projection.rs`: `merc_to_tile_px`, `MercBbox::buffered_tile`
  (line clip only), `WORLD_EDGE_SLACK`. `MercBbox` itself stays: data bounds,
  checkpoints, ocean band.
- `geometry/poly/clip_rect.rs`: `crossing_point`, `round_div` (to be shared,
  arithmetic unchanged).
- `geometry/poly/space.rs`: `shift_round` (`pub(super)`).
- `geometry/poly/frame/grid.rs`: `Grid`, `quantize_coord`,
  `coord_is_representable` (overlay interval `[-2^30, 2^30 - 1]`),
  `buffered_rect`, `cover` (exclusive low edge, world-clamped; polygon
  semantics, must not change).
- `geometry/line_merge.rs`: `CLIP_BOUNDARY_LO/HI` from `tiles::grid`,
  `on_clip_boundary`, `TEST_CLIP_BOUNDARY`. Unchanged in behaviour.
- `tile_model/merge.rs` and `pipeline/assemble/encode.rs`: consume encoded
  line commands; unchanged.
- `pipeline/checkpoint.rs`: `CHECKPOINT_VERSION = 12`.
- `telemetry/counters.rs`: `OsmPolygonCounters { copy_unrepresentable }`.
- Tests: `geometry_tests.rs` (`test_merc_to_tile_px_*`, `test_clip_line_*`,
  `test_simplify_*`, `test_simplify_tolerance_decreases_with_zoom`,
  `test_merc_bbox_subpixel_*`, `buffer_fraction_*`, `test_clip_rect_for_tile*`,
  `clip_rect_for_tile_extends_by_buffer`), `simplify.rs` inline
  (`dp_tests`, `subpixel_tests`, `closed_ring_tests`), `emit/tests.rs` (the
  line and point tests, the direct float calls, `zoom_set_parity_bruteforce`
  and its `planned_zoom_set` helper), `tile_model/merge/tests.rs`
  (`clip_boundary_matches_the_line_clip_contract`), `emit.rs` inline seam
  tests.

Failure history: `notes/rendering-fix-log.md` is gone from the tree
(`git show 9012f8f^:notes/rendering-fix-log.md`); its durable record is
`reference/rendering-postmortem.md`, whose S-H entries concern the deleted
float polygon clip, not lines. No earlier attempt to put lines on the integer
path exists (scout section 6.3). The line landings this spec must not undo:
d894876 (per-zoom from source), 3b5cdf2 (collapsed closed line kept as
out-and-back), 19d9a03 (closed-line start independence), 9ba2585 (merger
clip-boundary rule), 779e3fb (buffered tile enumeration), c3584b6 (world
slab refusal).

Neighbours, excluded and named: STR-013 in `notes/structural.md` (typed
tile-local geometry and clip-created endpoint provenance through sort
records; the merger keeps its positional guard here); CON-021 in
`notes/consolidations.md` (per-layer geometry policy; the Boundaries and
Streets exemptions and the z14 bypass move verbatim).

## Target

### Module `geometry/line/` (new; replaces `clip.rs` and the float half of `simplify.rs`)

```rust
// geometry/line/mod.rs
pub(crate) struct BaseLine {
    pub(crate) points: Vec<IntPoint>,   // Base<14>, consecutive duplicates removed
    pub(crate) pins: Vec<bool>,         // index-parallel
    pub(crate) closed: bool,            // classified BEFORE quantization
}
pub(crate) struct LineScratch { base: BaseLine, keep: Vec<bool>, simplified: BaseLine,
    stack: Vec<(usize, usize)>, piece: Vec<IntPoint>, tile: Vec<(i32, i32)>,
    rotation: Vec<usize> }
```

- `quantize.rs`:
  `fn quantize_line(src: &[Point], pins: &[bool], closed: bool, start_required: bool, out: &mut BaseLine) -> Result<(), Unrepresentable>`.
  Representability: every vertex `round(v * 2^26)` finite and inside the
  polygon overlay interval `[-2^30, 2^30 - 1]`, through the same
  `coord_is_representable` and `quantize_coord` the polygon quantizer uses
  (both widened from private to `pub(in crate::geometry)` in brick 1). The
  full `i32` range of the first draft is wrong: coordinate differences reach
  `2^32` there, `|cross|` about `2^65`, and `cross^2` overflows `u128`
  (review R1.1). The overlay interval keeps differences under `2^31`,
  `|cross|` under `2^63` and `cross^2` under `2^126`, and it costs nothing,
  since an antimeridian copy shifts by one world width (`2^26`) and the
  interval allows 16 each way. It also means a way copy polygons refuse is
  refused as a line too, and points (`quantize_point`) share the same bound:
  one rounding function and one refusal rule for every geometry kind.
  Checked per world copy, after the copy's float shift. Consecutive equal
  integers collapse with pins OR-ed, including across a closed cycle's
  storage boundary; the closing pin folds into index 0; `start_required` pins
  index 0 before any rotation. `closed` comes from the source's bit-identical
  float endpoints and is carried, never recomputed from integers (spar
  correction: an open way with near-coincident endpoints must not become
  closed, and a closed way that dedups below four stored points keeps the
  closed rule).
  Collapse (review R1.5): a copy whose vertices all quantize to one integer
  point returns `Ok` with a one-point `BaseLine`; `subpixel_at` cannot see
  that through a zero bbox for Boundaries and Streets, which skip it, so
  `emit_line_feature` returns 0 for any base line with fewer than two points
  before the zoom loop (the old `merc_bbox_is_subpixel` returned true for
  fewer than two points; this keeps that guard explicit). A closed line that
  dedups to two distinct points keeps `closed`, so its stored cycle is the
  out-and-back `A,B,A` and it emits as that out-and-back at every zoom where
  it survives, the 3b5cdf2 behaviour; a closed line that dedups to one point
  is the constant loop and emits nothing. Tests
  `quantize_collapse_to_one_point_emits_nothing` (open, closed, Streets) and
  `closed_streets_loop_deduping_to_two_points_is_an_out_and_back`.
- `simplify.rs`: `fn simplify(line: &BaseLine, tol: i64, out: &mut BaseLine, s: &mut LineScratch)`
  with `tol = RENDER_PX.get() << OSM_GRID.shift(z)` for z < 14 (`get()` is
  already `i64`; an `i64::from` would trip `clippy::useless_conversion`).
  Same structure as today: open lines keep both ends and partition at pins;
  closed lines run the two-sweep anchor search on the least rotation keyed
  `(y, x, required)` over the base cycle via `least_rotation_by`, output in
  source order, re-closed; a constant loop is removed; a nonconstant loop
  keeps its two-sweep chord. Metric is exact segment distance, strict `>`,
  first-in-span tie rule. Arithmetic (spar result): signed `i128` dot product
  and determinant, `u128` squared determinant (`|cross| < 2^64`). Per span
  with `L = |B-A|^2 > 0`, rank interior-projection points by `|cross|` and
  beyond-endpoint points by squared distance to that endpoint; compare the
  two winners once by `cross^2 div L` (unequal quotient decides; equal
  quotient with nonzero remainder means the interior point is farther; zero
  remainder is a tie, first-in-span wins). Keep test: interior
  `cross^2 > tol^2 * L` in `u128` (tol at most `16 << 14 = 2^18`), endpoint
  or `L = 0`: squared distance `> tol^2`.
- `cover.rs`: `fn line_cover(bbox: Rect<Base<14>>, z: u8) -> Option<CellRange<14>>`.
  Inclusive buffered rule in i64 with `ts = grid.tile_size(z)`,
  `b = 128 << shift`: `t_min = (min - b - 1).div_euclid(ts)` (equal to
  `ceil((min - b) / ts) - 1`, so the tile whose buffered upper edge equals
  `min` is included), `t_max = (max + b).div_euclid(ts)`
  per axis, each intersected with `[0, 2^z - 1]`; an empty intersection on
  either axis is `None` (replaces the float world slab: a copy beyond the
  world covers nothing; a polar line at base y `2^26` still lands in the last
  row). `Grid::cover` is not touched. The bbox passed in is the SIMPLIFIED
  line's base bbox, recomputed per zoom, as today's `run_for_zoom` does
  (DP can shrink the footprint at low zoom, and covering from the source
  bbox would enumerate and clip cells the simplified line never reaches,
  against a 5% bound; review R1.3). The once-computed source bbox feeds only
  `subpixel_at`.
- `clip.rs`: `fn for_each_piece(line: &[IntPoint], rect: Rect<Base<14>>, f: impl FnMut(&[IntPoint]))`.
  Liang-Barsky per segment with exact rational entry and exit parameters;
  each crossing computed from the ORIGINAL segment endpoints by the shared
  `crossing_point` on the axis that set the parameter; piece continuity
  decided from the parameters (an exit with t < 1 ends a piece, an entry
  with t > 0 starts one), never from snapped coordinate equality, so an
  outside excursion whose crossings snap together still splits, and a
  zero-length interior edge (`A,P,P,B`) does not. A corner touch contributes
  no edge. The rect is closed, so (review R1.4, R2.1):
  - a segment collinear with a buffered bound lies inside and emits as a
    piece on the `-128` / `4224` line (the merger's `on_clip_boundary` then
    treats those vertices as clip-created, as it does today for the float
    clipper's cut endpoints);
  - a vertex `P` on the bound with `A` and `B` both outside gives a
    zero-length entry and exit and emits nothing (it is a single point);
  - both cases are decided on quantized coordinates, so a source segment
    lying a fraction of a base unit outside the bound can newly emit on it,
    and a segment crossing the bound near an endpoint can enter at a
    different place: `(-0.49, 0)` to `(0.51, 100)` (z14 units, bound
    `x >= 0`) enters at `(0, 49)` in float but quantizes to `(0, 0)`,
    `(1, 100)`, wholly inside. This is the cost of clipping after
    quantization and is accepted; brick 3's gate adjudicates it (below).
  Named tests: `clip_segment_collinear_with_the_bound_emits_on_it`,
  `clip_vertex_touching_the_bound_from_outside_emits_nothing`,
  `clip_quantization_moves_the_entry_near_an_endpoint`,
  `clip_parallel_segment_a_quarter_unit_outside_becomes_a_boundary_piece`.
  Bypass (no clipping) when the bbox lies inside the cell's BUFFERED base
  rect: clipping is the identity there, and this matches today's
  single-tile fast path (review R1 minor).
- `tile.rs`: `fn localize_piece(piece: &[IntPoint], cell: Cell<14>, out: &mut Vec<(i32, i32)>)`:
  `shift_round` each coordinate (shift from the grid), drop consecutive
  duplicates, subtract `(tx * 4096, ty * 4096)`. A piece with fewer than two
  distinct points emits nothing. Cut endpoints land exactly on `-128` /
  `4224` because `buffered_rect` bounds are multiples of `2^shift`.
  `fn localize_point(p: IntPoint, z: u8, tx: u32, ty: u32) -> (i32, i32)` the
  same, one point. At z14 the shift is 0 and both localizers take an
  identity path: `shift_round` debug-asserts `s > 0` and computes
  `1 << (s - 1)`, so it must not be called with 0 (review R2.5). The
  polygon side already special-cases shift 0 (`rescale_shape`).

`shift_round` becomes `pub(in crate::geometry)` (body and its `s > 0`
precondition unchanged); `crossing_point` and `round_div` move from
`poly/clip_rect.rs` to `poly/space.rs` with the same bodies and
`pub(in crate::geometry)` visibility, and `Axis` (today `pub(super)` in
`space.rs`) is widened to `pub(in crate::geometry)` with them, since
`crossing_point` takes it (review R2.5). `quantize_coord` and
`coord_is_representable` in `poly/frame/grid.rs` are widened from private to
`pub(in crate::geometry)` so `quantize_line` calls the one rounding function
(review R1.8). `least_rotation_by` moves to `geometry/rotation.rs`; the float
`least_rotation` is deleted.

### `emit.rs`

- `emit_line_feature(osm_id, copy: &[Point], pins, start_required, closed, m, z_lo, z_hi, records, scratch) -> u64`:
  quantize the copy (refusal increments a new
  `OsmLineCounters { copy_unrepresentable }` group, `osm_line_` prefix, beside
  `OSM_POLYGON`, reset with the others); compute the base bbox once; zoom loop
  from `z_hi` down: z14 uses the base line verbatim; else, unless
  Boundaries or Streets, break when `subpixel_at(bbox, z)` (shared with
  polygons, below); simplify; break when the simplified line has fewer than
  two points (pre-rounding, zoom-independent, the existing argument holds on
  fixed base source, anchors and pins); per covered cell clip, localize, apply
  `line_is_subpixel` on the tile coordinates unless the size filter is
  skipped (z14, Boundaries, Streets, unchanged), encode, push.
- World copies: keep `antimeridian_shifts_for_bbox` on the float bbox (copy
  eligibility decided before rounding, spar correction), apply the float
  shift, quantize each copy directly - as `emit_polygon_feature` does.
- `canonical_seam_line` runs after quantization on the base cycle using
  `least_rotation_by` with the `(y, x, required)` key; same condition
  (`crosses_seam && !line_start_required`), same pin rotation.
- Points: tile ownership unchanged - the float floor of `p * 2^z` after the
  existing world admission (`tile_range` with `WORLD_EDGE_SLACK`, kept for
  points only, spar correction), clamped, one tile per zoom. Encoding is
  `localize_point(OSM_GRID.quantize_point(p)?, z, tx, ty)`; a point rounding
  onto the east edge of its west tile encodes 4096. Node arm stays unwrapped;
  derived points wrap before quantizing. A point failing `quantize_point`
  emits nothing (unreachable for admitted points; debug-assert).
- `fn subpixel_at(bbox: Rect<Base<14>>, z: u8) -> bool` replaces both
  `polygon_z_start_base`'s inline test and `merc_bbox_is_subpixel`:
  `z < 14 && diag^2 < (16 << shift)^2` in i128. `polygon_z_start(merc, ...)`
  is deleted; way polygons pass `shape_base.bbox()` to the base version. The
  zoom plan's root stays derived from the layer's profile range
  (`polygon_zoom_plan`, unchanged). `shape_base.bbox()` is the bbox of the
  same positions rounded, so it differs from the float bbox by at most one
  base unit per side; only polygons whose diagonal sits within that of one
  pixel at some zoom change `z_start`. For those the change is NOT confined
  to the first zoom (review R2.3; R1.6 assumed it was): the pyramid clips
  every zoom from the root's fragments, so a moved root reaches each
  descendant along a different path (the `polygon_zoom_plan` doc says
  exactly this), and `polygon_z_bottom_after_caps` drops the whole polygon
  when the cap is exceeded at the root but only truncates the bottom when it
  is exceeded at a descendant. Brick 2's gate adjudicates both.
- `FeatureGeometry::Way` gains nothing; `closed` is computed by the caller of
  `emit_line_feature` from the float copy's endpoints.

### Deleted

`geometry/clip.rs`; in `simplify.rs` everything float (`simplify_*`,
`simplify_closed`, `dp_*`, `find_farthest`, `perp_dist_sq`,
`simplify_tolerance`, `SIMPLIFY_PIXELS`, `merc_bbox_is_subpixel`, `least_rotation`
(its other production caller, `canonical_seam_line` in `emit.rs`, moves to
`least_rotation_by` in the same brick, so no import dangles),
`is_own_reverse`), the file reduced to `line_is_subpixel` and
`MIN_LINE_EXTENT_SQ`, which move into `geometry/line/tile.rs`, and the file is
removed. The `closed_ring_tests` assertions built on `is_own_reverse` pin the
3b5cdf2 out-and-back; `collapsed_closed_line_keeps_its_two_sweep_chord` and
`closed_streets_loop_deduping_to_two_points_is_an_out_and_back` replace them
explicitly, carrying that guard forward. In `tiles.rs`:
`to_tile_coords_into`, `buffered_line_bbox`, `is_single_tile`,
`BUFFER_FRACTION`, `float_and_integer_tile_buffers_agree`, and the float
`EXTENT`. That constant has two users (review R1.7): `projection.rs`, whose
only use is in `merc_to_tile_px`, so its import goes in brick 2 with that
function; and `svg.rs`, which uses it as an `f64` in arithmetic
(`f64::from(width) * EXTENT`, `EXTENT / extent`), so brick 3 switches it to
`f64::from(tiles::grid::EXTENT)` at each use (or a local `const`), not a
bare rename. In `projection.rs`: `merc_to_tile_px` (brick 2),
`MercBbox::buffered_tile` (brick 3). The `geometry/mod.rs` header is rewritten to name
`line` and `poly` as the two integer emitters over one quantizer.

## Contract changes (`reference/coordinates.md`)

The point encoding paragraph is rewritten in brick 2's commit, which is when
points change (review R2.6): points quantize `round(v * 2^26)`, rescale by
`shift_round` and subtract the origin; ownership stays the float rule with
world slack. Everything else is rewritten in the landing commit of brick 3,
never before:

- "Tile coordinates and integer polygons" becomes "Tile coordinates": one
  quantization `round(v * 2^26)` for OSM lines, points and polygons, per-zoom
  `shift_round`, origin subtraction; the float formula is removed. One
  representability bound, the overlay interval, for every kind. Line cover
  rule as in `cover.rs`; clipping is on quantized coordinates against the
  closed buffered rect, with the collinear and touching cases stated.
- The rewrite cites neither `.plans/scout-str014.md` nor the spar session
  id; those are provenance for this note only (review R1 minor).
- "Tolerance, area, and vertex identity": line tolerance is
  `16 << (14 - z)` units of the z14 base grid, the bound is against the
  quantized source; "farthest-pair chord" is reworded to "two-sweep chord";
  start independence is stated for a fixed annotated base cycle; add: a
  clipped piece emits only if it keeps a nonzero edge after rescaling, so a
  loop whose chord ends round together at a zoom emits nothing there (spar
  finding: this can newly drop a loop the old single rounding drew; accepted,
  recovery would be new policy the item does not ask for). State the vertex
  identity invariant in the narrowed form of the Goal section.
- Implementation file list gains `geometry/line/`.

## Bricks

Each brick is one commit; `brokkr check` and `elivagar verify` are green at
every boundary. Output-changing bricks rotate the corpus inside the commit.
Commit first, then bench. Baseline for every performance verdict: plantasjen,
`782d47c`, `brokkr bench tilegen --dataset denmark --variant locations`,
result `9390983a`, 11131.936 ms best of 3. Bound: a brick is reverted if its
best-of-3 exceeds the baseline by more than 5% (11688 ms), the bound earlier
geometry landings used (`reference/performance.md`, "Coordinate space
typing").

Shared gate commands (referred to by letter below):

```
G1  brokkr check
G2  brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark --variant locations
G3  brokkr run elivagar-devkit -- archive --dataset denmark --variant locations
    brokkr run elivagar -- verify <path from G3>
G4  node scripts/validate/earcut-oracle.mjs <path from G3> all
G5  node scripts/validate/boundary-line-oracle.mjs <path from G3>
G6  brokkr run elivagar-corpus -- check --dataset denmark --variant locations
G7  brokkr run elivagar-corpus -- regress --dataset denmark --variant locations
        --against-commit <previous commit> --against-variant locations
        --tol T --max-moved 100000000 --json
G8  brokkr run elivagar-corpus -- bless --dataset denmark --variant locations --rotate
G9  brokkr bench tilegen --dataset denmark --variant locations
```

G7 needs the previous commit's archive: build it first with
`brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark --variant locations`
at that commit (it is the previous brick's G2 output, already in
`data/tilegen/`). `--max-moved` is set out of the way on purpose; the verdict
is read from the report criteria each brick states. G4 and G5 pass at
exit 0.

What G7 measures, which the criteria below are written against (review R1.2,
R2.2): a matched feature's distance is the symmetric DISCRETE Hausdorff over
vertex sets, ring to ring, rounded up (`ceil_sqrt`,
`crates/corpus/src/gate/regress/geometry.rs`), and anything over `--tol` is
classified structural. It is not segment distance. So a DP vertex-set
change is a large "move" even when both outputs are within tolerance of the
source (a midpoint one build keeps and the other drops on a 200-unit span
sits about 100 units from the nearest surviving vertex), and a diagonal
one-unit-per-axis move reports 2, not 1. Neither is calibrated as a gate for
DP output; the regress numbers below are attribution, and the categorical
verdicts are the unit and property tests plus G4, G5 and the visual check.

### Brick 1 - shared integer primitives, no output change

- Move `crossing_point` and `round_div` to `poly/space.rs`; widen
  `shift_round` visibility; move `least_rotation_by` to
  `geometry/rotation.rs`.
- Add `geometry/line/` (`quantize`, `simplify`, `cover`, `clip`, `tile`) with
  unit tests, not yet called from production (`#[cfg_attr(not(test), allow(dead_code))]`
  only on the items brick 2 wires; removed there).
- Unit tests (named, required): `quantize_carries_closure_from_the_source`
  (open way with endpoints one base unit apart stays open; closed way
  deduping to three stored points stays closed);
  `quantize_ors_pins_across_collapsed_runs_and_the_storage_boundary`;
  `quantize_refuses_a_copy_outside_i32`; `dp_exact_matches_rational_reference`
  (random i32-range spans against a `num`-free reference using i128/u128
  long comparison written in the test); `dp_keeps_strictly_over_tolerance`;
  `closed_dp_independent_of_rotation_for_a_fixed_base_cycle`;
  `collapsed_closed_line_keeps_its_two_sweep_chord`;
  `cover_includes_the_low_side_tile_on_an_exact_buffer_edge`;
  `cover_beyond_the_world_is_empty`; `cover_polar_row_lands_in_last_row`;
  `clip_reversed_segment_gives_identical_crossings`;
  `clip_outside_excursion_whose_crossings_snap_together_still_splits`;
  `clip_zero_length_interior_edge_keeps_one_run`;
  `clip_cut_endpoints_rescale_onto_the_buffer_bound` (every z and shift);
  `localize_matches_polygon_localize_for_a_shared_vertex` (the CON-012
  property: one `Point`, quantized by `OSM_GRID.quantize_into` in a polygon
  and by `quantize_line` in a line, both localized at z0..z14 - z14 through
  the identity path - identical);
  `dp_output_within_tolerance_of_the_quantized_source` (property test: every
  quantized source vertex lies within exact segment distance `tol` of the
  simplified line, the categorical replacement for a regress threshold on
  DP output); `localize_point_at_z14_matches_the_float_formula` (at shift 0
  `(v * 2^14 - tx) * 4096` is exact in f64, so old and new encodings are
  bit-identical for admitted points, including a point exactly on a tile
  edge encoding 4096); `localize_at_z14_takes_the_identity_path`;
  plus the collapse and clip-boundary tests named under Target.
- Gates: G1; G2; G3 zero errors (review R2.6: the every-boundary `verify`
  promise); G6 exit 0 (byte-neutral: nothing new is called; ocean and
  polygon arithmetic moved, not changed, so no `OCEAN_POLICY_VERSION` bump).
  Off every measured path in effect; G9 not owed, G6 confirms neutrality.

### Brick 2 - points on the integer frame; way polygons on the base z_start

- Point encoding as in Target; delete `merc_to_tile_px` and its tests
  (`test_merc_to_tile_px_*`), port `emit/tests.rs` point assertions to
  expected integers via `localize_point`.
- `subpixel_at`; way polygons switch from `polygon_z_start` to the base
  version; delete `polygon_z_start`; port `zoom_set_parity_bruteforce` /
  `planned_zoom_set` to `subpixel_at` on the quantized bbox.
- `CHECKPOINT_VERSION` 12 to 13.
- Delete the `tiles::EXTENT` import from `projection.rs` with
  `merc_to_tile_px`.
- `reference/coordinates.md` point-encoding paragraph rewritten (Contract
  changes).
- This brick's only polygon change is way-polygon `z_start`; it is not
  pyramid code, so the Stopping rule's "polygon pyramid never changed" still
  holds.
- Gates: G1; G2; G3 zero errors; G4; `node scripts/validate/ring-cap-census.mjs <path> all`
  0 over the cap (a moved root changes every descendant's clip path, so ring
  counts can move at any zoom of an affected polygon); G6 exits 1 naming
  changed tiles; G7 run twice. With `--tol 2`: point layers report zero
  structural (a per-axis move of 1 reports up to `ceil(sqrt 2) = 2`; the
  per-axis bound itself is asserted by `localize_matches_polygon_localize_*`
  and the z14 bit-identity test, not by regress), and at z14 zero point
  moves at all. Polygon layers: every changed feature must be a way polygon
  whose float and base `z_start` differ. Attribution: brick 2 emits a
  counter `osm_polygon_z_start_moved` (computed by evaluating the deleted
  float rule in a `#[cfg(debug_assertions)]` shim for this one brick's
  adjudication run only, then removed before the commit) and the
  implementer checks every polygon feature id in G7's JSON against the ids
  that shim logged; changes may be tiles added or removed at the first zoom,
  geometry changes at any descendant zoom of such a polygon, or a polygon
  dropped or truncated by the fanout cap's root-versus-descendant rule. Any
  changed polygon feature outside that set refutes the brick. Then G8 in
  the same commit; G9 within bound.

### Brick 3 - lines on the integer pipeline; float machinery deleted

- `emit_line_feature` as in Target; `canonical_seam_line` on base ints;
  `OsmLineCounters`; every deletion listed under Deleted; `svg.rs` import;
  `geometry/mod.rs` header; `reference/coordinates.md` rewrite;
  `tile_model/merge/tests.rs::clip_boundary_matches_the_line_clip_contract`
  rewritten to assert `localize_piece` of a cut endpoint equals
  `TEST_CLIP_BOUNDARY` at every zoom (the link becomes construction, not a
  float/integer agreement); `CHECKPOINT_VERSION` 13 to 14; `emit/tests.rs`
  line tests ported (expected coordinates through the integer helpers; the
  semantics they pin - from-source per zoom, pins, closed start, buffered
  neighbour, seam tiles, single-point skip - unchanged); CHANGELOG entry
  under Unreleased; remove the STR-014 entry from `notes/structural.md` and
  the CON-012 entry from `notes/consolidations.md`.
- Gates: G1; G2; G3 zero errors; G4; G5 exit 0 (the boundary gate: duplicate
  categories at 0; the spar named one new way to produce a duplicate - two
  distinct sub-lines a fraction of a base unit either side of a buffer edge
  now both clip onto it and encode identically at z14, where the merger's
  dedup does not run; if G5 fires, attribute with `line-probe.mjs` before
  anything else); G6 exits 1; G7 with `--tol 1`, criteria at z14: a line
  feature none of whose vertices lies on a buffered bound in either archive
  reports zero distance (at shift 0 the old float encoding is exact and
  equals the new one, except exact-half ties at negative local coordinates,
  which round away from zero in tile space and up in base space and so may
  move 1); every other z14 line difference must be on a feature with a
  vertex on `-128` / `4224` in one of the two archives - a moved cut
  entry, which can move far along the bound as the `(0, 49)` versus `(0, 0)`
  fixture shows, or a new or vanished piece lying on the bound from a
  segment within half a base unit of it - and the implementer spot-checks
  a sample of them with `line-probe.mjs`. At z0-z13 line layers the regress
  report is attribution only, not a verdict: vertex-set changes from DP on
  inputs that differ by up to a unit are expected and the discrete
  Hausdorff has no calibrated bound for them (a feature can also show as
  missing or added in a tile, not as a component-count change, when its
  only piece there rounded to a point). The z0-z13 verdict is
  `dp_output_within_tolerance_of_the_quantized_source`, G4, G5 and the
  visual check; the report's per-layer counts are recorded in the commit
  message for the record. Then G8 in the same commit;
  G9 within bound, with `brokkr bench --hotpath tilegen --dataset denmark --variant locations`
  recorded against the commit for `emit_line_feature`.
- Human visual check in MapLibre against the previous commit's archive:
  denmark z12/2191/1280 (Copenhagen: streets and boundaries against landuse
  edges - shared vertices should now sit exactly on polygon edges) and z7/67/40
  (seam-probe control tile); norway z13/4319/2421 (the historical false
  splice; the two boundary ways must stay separate), on the `locations`
  variant: build both sides with
  `brokkr run --with elivagar elivagar-devkit -- tilegen --dataset norway --variant locations`
  at the previous commit (via `brokkr run --with-commit`) and at this one,
  resolve each with `elivagar-devkit -- archive --dataset norway --variant locations --commit H`
  (review R2.6; download norway first with `elivagar-datasets` if the host
  has not registered it). Correct is: no visible
  change at render scale, no broken street continuity across tile edges, no
  spliced boundary.
- After landing, record the G9 numbers hash-anchored in
  `reference/performance.md` under a new "Integer line pipeline" heading.

## Stopping rule

In scope: OSM line and point emission, way-polygon zoom start, the shared
primitives they need, the contract text, the checkpoint version. Out of scope:
the polygon pyramid, overlay and ocean arithmetic (moved, never changed; no
policy bump); the line merger's behaviour; endpoint provenance and typed
tile-local geometry (STR-013); per-layer policy consolidation (CON-021);
recovery of loops whose chord rounds to a point (named in the contract as
accepted behaviour); centroid and point-on-surface placement (float surface
math stays, only its encoding moves).

## Review consolidation

Reviews R1 and R2 checked against HEAD `782d47c`. These findings were
accepted and folded in above:

- R1.1: the i32 bound overflows `u128`. Lines now use the overlay interval.
- R1.2 and R2.2, merged: regress uses discrete vertex Hausdorff, and the
  low-zoom p100 bound could fail on a correct build. That bound is
  replaced by a property test, with regress kept as attribution.
- R1.3: the cover takes the simplified bbox per zoom.
- R1.4 and R2.1, merged: collinear and touching cases on the bound, and the
  movement of quantize-then-clip at z14. The z14 criterion is restated.
- R1.5: collapse behaviour is specified and tested.
- R1.7: the two users of the float `EXTENT`, each with its brick and the
  f64 conversion in svg.
- R1.8: the private `quantize_coord` is widened and shared.
- R2.3: a moved root changes descendants and the fanout outcome. Brick 2's
  adjudication is extended.
- R2.4: points use `--tol 2` with a per-axis test.
- R2.5: z14 identity path, and `Axis` visibility.
- R2.6: G3 added to brick 1, the point contract moved to brick 2, and the
  Norway recipe.
- All R1 minors: `useless_conversion`, the `least_rotation` caller in emit,
  carrying the `is_own_reverse` guard forward, the buffered bypass, the z14
  point bit-identity test and zero-move criterion, the Stopping-rule wording
  for brick 2, and no note citations in the reference rewrite.

Rejected:

- R1.6, in part. R1.6 holds that the `z_start` switch "only adds or removes
  whole zooms of an otherwise unchanged pyramid" and that ring-cap cannot
  move except at the first zoom. That is wrong. The `polygon_zoom_plan` doc
  and the pyramid's clip-from-root construction mean a moved root changes
  every descendant's path, and the fanout cap treats root and descendant
  overflow differently (R2.3). Its other half was accepted: the bbox
  differs by at most one base unit per side, and brick 2 must say that
  `z_start` is its only polygon change.
- R1 minor on brick 1 neutrality ("fine as written"). It asked for no
  change, so none was made.
