# Typed tile-local geometry, per-layer polygon policy, and the geometry dependency edges

Implementation specification. Written against
`reference/technical-implementation-spec.md`. Spawned from
`notes/structural.md` (typed tile-local geometry instead of MVT command
streams as the internal representation, including its 2026-11-17
performance account; and the remaining "dependency edges that point the
wrong way" bullet, the geometry engine depending on the MVT encoder) and
`notes/consolidations.md` (which layers get which geometry policy). The
survey inventory it was checked against is `.plans/scout-str013.md`, which
is gitignored and local to the writing host; section 2 restates everything
this spec relies on from it, so the spec does not depend on that file.

HEAD at writing: `400adf3`.

## 1. Outcome

When this spec is laid:

- The geometry engine emits typed tile-local geometry. Nothing under
  `crates/lib/src/geometry/` imports `mvt`, `tile_model`, `ocean` or
  `wire_format`.
- The sort payload carries format-neutral typed geometry: absolute i32
  tile-local points, part descriptors carrying polygon ring roles and line
  endpoint boundary flags. MVT delta/zigzag exists only inside the MVT
  encoder.
- Assembly compiles each layer from borrowed record views. Same-attribute
  merging is linear grouping; a merged feature is a list of source views;
  there is no command-stream rebasing, no tombstone, no owned per-feature
  geometry copy, and no packed/feature/layer staging buffers.
- The line merger consumes typed parts with boundary flags and no longer
  knows the clip buffer. Its output is a function of the input segment
  multiset.
- MLT builds polygons from carried roles; no generation path reclassifies
  rings by winding.
- Sort ties are broken by an explicit logical record order, not by payload
  bytes.
- Polygon simplification policy is a typed value (`ZoomPolicy`) produced by
  a `PolygonPolicy` implementation per producer; per-layer facts live in the
  Shortbread layer table; the engine knows no layer names.

## 2. Survey of the ground (verified at HEAD)

Producers of geometry words:

- `geometry/poly/frame/cell.rs` `localize` / `append_translated_ring`:
  translate rings to tile-local `(i32, i32)` in `IntEmitScratch.tile_points`
  with ranges in `tile_ranges`, orient by `RingRole::orientation()`, then
  `mvt::encode_polygon_ranges` into `geom_buf`. Callers: `emit_cell`
  convex fast path and `emit_normalized`. Roles are known here and thrown
  away.
- `geometry/poly/encode.rs` `emit_full_tile`: buffered square
  `(-128,-128) (4224,-128) (4224,4224) (-128,4224)` closed, same encoder.
- `PyramidSink = &mut dyn FnMut(TileAddr, &[u32], PyramidEmitKind)`
  (`pyramid.rs`). Implementations: `emit.rs` `emit_polygon_feature` and
  `emit_multipolygon_feature` (byte-identical closures ignoring the kind),
  `ocean/emit.rs` `ocean_sink` (FullFill substitutes
  `FULL_FILL_FEATURE_ID`), test sinks in `pyramid.rs`, `cell.rs`,
  `ocean/emit.rs`, `emit/tests.rs`.
- `emit.rs` `emit_point_in_world_copy` (`mvt::encode_point`) and
  `emit_line_feature` (`localize_piece` then `mvt::encode_linestring`).
- `FeatureRecordSink::push_feature(key, osm_id, GeomType, &[u32], attrs)`:
  `RecordSink`, `Vec<SortRecord>`, `NamespacedFeatureSink` (emit.rs),
  `FeatureSpillSink` (`pipeline/relations.rs`); ocean writes
  `append_feature_data_with_attrs` directly.

Encoder cleanup rules that byte identity depends on (`mvt/mod.rs`):
`encode_polygon_ring` ignores rings under 4 points, drops the explicit
closing point, emits MoveTo for the first point, LineTo for each point
unequal to the cursor, discards the ring (cursor restored) when fewer than
2 LineTo remain, ClosePath leaves the cursor at the last LineTo vertex.
`encode_linestring` emits nothing for fewer than 2 distinct points.
`encode_point` is MoveTo(1). The ring encoder does not test area: a closed
input such as `(0,0) (1,0) (2,0) (0,0)` keeps two LineTo and is emitted
with zero area (the MLT fixture
`lone_zero_area_ring_encodes_as_a_degenerate_polygon` exercises the
consumer side of this). Rings are oriented by `RingRole::orientation()`
before encoding, so a nonzero-area ring always has the sign of its role.
No producer emits a multipoint.

Transport and assembly:

- `wire_format.rs`: `u64 id LE, u8 geom_type, u32 word count, u32 words,
  attrs`. "The geometry command stream is copied as written."
- `sort/key.rs` `record_cmp`, `sort_records_total`,
  `sort_payload_records_total` (8-byte big-endian payload prefix), used by
  `sort/merge.rs` (`merge_before`, heap) and `sort/format.rs`
  (`ChunkReader::read_record_into`). Order inside an equal `SortKey` is the
  raw payload bytes: id little-endian bytes, geom_type, the word count as
  its little-endian bytes (low byte first, not numeric), the MVT word
  bytes, then attributes.
- `sort/format.rs` chunk layouts: multi-section files start with an 8-byte
  per-compression magic (`ELVGSRT1`, `ELVGSRL1`, `ELVGSRS1`), a `u32`
  section count and a 16-byte-per-entry table (header end
  `12 + 16 * count`); whole-partition files carry no magic, a plain one
  starts with a `u32` record count (the `map_or(4, ..)` data base in source
  slicing), a compressed one puts that count inside the frame.
- `pipeline/assemble/encode.rs` `add_sort_record`: owned `Vec<u32>` copy
  per feature (unsafe `copy_nonoverlapping`), two owned strings per new
  string value. `prepare_tile_layers`: merge on every layer but Ocean, then
  `merge_connected_lines` below z14 else `split_oversized_lines`.
- `tile_model/merge.rs`: `append_geometry` decodes and rebases,
  `merge_same_attr_geometries` stable-sorts by `(geom_type, tags)` where
  tags are per-layer interned `(key, value)` indices (`add_sort_record`
  interns strings by content and scalars by value), so HEAD's group
  identity is already the decoded tuple, not the attribute bytes;
  survivor keeps first position, id cleared, secondaries tombstoned with
  empty geometry; `merge_connected_lines` decode, merge, re-encode, debug
  decode plus `check_merge`.
- `mvt::encode_tile_into` / `encode_layer`: alphabetical key table,
  values sorted by (type rank, bits or string), tag remap, id field
  whenever present, packed geometry, then feature, layer and tile buffers.
- `mlt.rs` `decode_feature_geometry`: re-parses words into `geo_types`,
  `group_rings` by winding, per-feature `MltEncodeError::GeometryDecode`.
- `geometry/line_merge.rs` `on_clip_boundary`: position proxy
  (`-128`/`4224`, from `geometry::tiles::grid::BUFFER_UNITS` and `EXTENT`;
  `geometry::poly::space` re-exports the same two constants as
  `TILE_BUFFER_I32` and `TILE_EXTENT_I32`). `merge_line_segments` output depends on segment order
  (starts sorted by `(x, y, seg_idx, is_back)`, pass 2 in index order);
  `dedup_parallel_segments` keeps the first of a line and its reverse.
- `RawBatch` / `PendingTile` (`pipeline/assemble/mod.rs`) hold every record
  of a tile in one slab for the whole encode call, so borrowed views are
  sound for the duration of `encode_tile_mvt` / the MLT path.

Policy (consolidations entry):

- `emit.rs` `polygon_min_area` (zero at z14 and for `StreetPolygons`,
  `Bridges`), `polygon_dp_tol` (`RENDER_PX * tol_scale` rounded, 0 at z14),
  `subpixel_at` / `polygon_z_start_base` (no layer exemption),
  `skip_size_filter = matches!(layer, Boundaries | Streets)` (the
  "decided twice" bullet is stale since `400adf3`; the layer-name test in
  emit remains).
- `ocean/policy.rs` `ocean_params`: VW, `ocean_dp_tol` 16, `ocean_min_area`
  `MIN_POLY_AREA_AREA`, `OCEAN_VW_AREA_2X` 256 doubled.
- `cell.rs` `emit_cell`: window thinning iff `dp_tol > WINDOW_DP_TOL` (2),
  convex admission iff `dp_tol > 0`, VW threshold from
  `simplify.rs` `vw_area_threshold` (sign of dp_tol only, imports
  `ocean::OCEAN_VW_AREA_2X`). `simplify_pinned_dp` at tol 0 is the
  identity.

Upward edges from `geometry/`: `poly/frame/cell.rs` and `poly/encode.rs` to
`mvt`; `poly/frame/cell.rs` and `poly/pyramid.rs` to
`tile_model::consumer_limits::MAX_FEATURE_RINGS` (while `tile_model`
imports `geometry`); `poly/simplify.rs` to `ocean::OCEAN_VW_AREA_2X`;
`poly/polygon.rs` sealed `PolygonView` impl for
`ocean::emit::OceanSource`. Other crate imports under `geometry/`, which
this spec leaves alone: `tiling`, `telemetry` and `shortbread` (from
`multipolygon`), `node_index::LatLonE7` (`multipolygon/mod.rs`,
`multipolygon/lift.rs`), and `test_support` in tests.

Ocean artifact retention (`ocean/retention.rs`): before `ocean-build`
replaces the active artifact it hard-links the outgoing file to
`<stem>-v<policy_version>-<key_prefix>-<build_date>.pmtiles` beside it and
removes older retained generations. A second rebuild with the same version,
key and date replaces that link, so the outgoing generation survives exactly
one rebuild.

Consumers that must not change behaviour: `tile_detail`, `verify`, `svg`,
`diag`, `inspect` (decode archive bytes through `tile_model::commands`,
which stays the one command decoder), the corpus crate (own decoders),
`archive` dedup (compares compressed bytes), artifact splice
(`encode_tile_mvt` settles survival before reading the artifact,
rejects computed ocean on a splice tile, appends the ocean field last;
`plan_artifact_items`).

Failure history: no prior attempt at a typed tile geometry exists
(`git log -S TileGeom`, `TilePolygon` find only notes). The ClosePath
cursor defect (`reference/rendering-postmortem.md`) is the reason the
encoder's literal-word tests and the earcut oracle gate every brick that
touches encoding. `notes/rendering-fix-log.md`, which the contract names as
the failure ledger, does not exist at HEAD; the postmortem and git history
are the record used.

## 3. Shapes considered

- **A. Typed handoff only.** The sink receives a typed polygon view;
  producers call the MVT encoder into the same command-word payload. Fixes
  the geometry-to-mvt edge byte-identically, but every consequence the item
  lists stays (command stream is still the transport and the tile model,
  decoders in the merger and MLT, rebasing, tombstones, role loss).
  Rejected as the target; kept as brick 2, a coherent byte-identical
  landing on the road.
- **B. MVT words kept in the payload, decoded once at assembly into a typed
  model.** Keeps sort order trivially, but MVT stays the internal format,
  delta encoding at emission and decoding at assembly both remain, and
  roles are still lost in transit. Rejected.
- **C. Typed end to end with an owned model** (`TileGeom` with owned
  `Vec`s per feature at assembly). Meets the correctness contract, but has
  no correctness advantage over checked borrowed views and keeps the
  per-feature copy the performance account names as the largest assembly
  cost. Rejected.
- **D. Typed end to end, borrowed assembly model (chosen).** Typed,
  checked geometry from the engine through the sort into both encoders;
  views borrowed from the batch slab; owned geometry only where the line
  merger constructs new lines.

Rejected within D, with reasons:

- **Numeric feature-id tie order.** Changes paint order across features:
  two overlapping rank-0 land polygons with ids 12 and 2562 swap (LE bytes
  `0c 00..` versus `02 0a..`), with different fills. The id tie field
  therefore compares the id's little-endian byte sequence, as the
  preserved legacy cross-feature paint order.
- **Reproducing the full legacy tie order** (computing MVT words lazily in
  the comparator). It would keep record order a function of the MVT
  encoding the transport no longer carries, so the next encoding change
  would reorder silently again. The residual order change is accepted and
  named (section 6, brick 4a).
- **Attributes ahead of geometry in the tie order.** It would reorder
  records with equal id and kind but different attributes by attribute
  bytes where HEAD ordered them by geometry, and since assembly places each
  attribute group at its first member, it could swap the paint order of
  two separately rendered features. Geometry therefore precedes attributes,
  in HEAD's field order.
- **Clip-created endpoint bits from the clipper's entry/exit parameters.**
  Two bits cannot prove connectivity: a vertex exactly on the bound
  followed by an outside vertex ends a piece with `exit.num == exit.den`,
  and two unrelated authored endpoints can round onto the same bound
  point. Dropping the positional guard would fabricate joins. Instead the
  localizer, which owns the buffered rect, flags every piece endpoint lying
  on that bound after localization: exactly today's merge rule, carried as
  data, so the merger no longer knows the buffer. No join-rule change is
  made.
- **Varint-delta payload.** An independent size optimisation; fixed-width
  absolute coordinates are the same 4 bytes per value as today's zigzag
  words and are what makes O(1) borrowed views possible. Out of scope.
- **Sharing attribute bundles across records** (one per visibility
  interval, from the performance account's emission and sort additions).
  That needs a persistent side store reachable from every partition and is
  the separate entry PERF-011 in `notes/performance.md`. Excluded as a
  separate item.
- **Unsealing `PolygonView`** for ocean. `Polygon::copy_from_view` ignores
  role values and trusts iteration order; widening it widens a trusting
  contract. Replaced by a geometry-owned borrowed view with an explicit
  outer and ordered holes.

## 4. Target artifacts

### 4.1 `crates/lib/src/geometry/tile_geom.rs` (new)

Owns tile-local typed geometry and the consumer limits (moved from
`tile_model/consumer_limits.rs`, which is deleted; `MAX_FEATURE_RINGS = 500`
keeps its doc).

```rust
pub(crate) type TilePoint = (i32, i32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum GeomKind { Point = 1, Line = 2, Polygon = 3 }

/// One part descriptor: vertex count and kind-specific flags.
/// Ring: bit 0 role, bit 1 zero. Line: bit 0 start on bound, bit 1 end on
/// bound. Point: bits 0..=1 zero. `from_raw` rejects a nonzero bit the kind
/// does not define.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Part(u32); // bits 0..=1 flags, bits 2..=31 vertex count

impl Part {
    pub(crate) const MAX_VERTICES: u32 = (1 << 30) - 1;
    pub(crate) fn ring(role: RingRole, len: u32) -> Self;
    pub(crate) fn line(len: u32, ends: LineEnds) -> Self;
    pub(crate) fn point() -> Self; // len 1, flags 0
    pub(crate) fn len(self) -> usize;
    pub(crate) fn role(self) -> RingRole;   // bit 0: 0 outer, 1 hole
    pub(crate) fn ends(self) -> LineEnds;   // bit 0 start on bound, bit 1 end
    pub(crate) fn raw(self) -> u32;
    pub(crate) fn from_raw(kind: GeomKind, raw: u32) -> Result<Self, GeomError>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LineEnds { pub start_on_bound: bool, pub end_on_bound: bool }

/// A checked borrowed view over wire-form storage: part words as
/// `[u8; 4]` LE, points as `[u8; 8]` (x then y, each i32 LE), read
/// unaligned. The one read API for record payloads and for owned buffers.
#[derive(Clone, Copy)]
pub(crate) struct GeomView<'a> { kind: GeomKind, parts: &'a [[u8; 4]], points: &'a [[u8; 8]] }

/// A run of points inside a view; `get(i) -> TilePoint`, `iter()`, `len()`.
#[derive(Clone, Copy)]
pub(crate) struct PointsView<'a>(&'a [[u8; 8]]);

/// Owned builder output and scratch (producers, line merger). Stores the
/// wire form directly: builders take `Part` and `TilePoint` values and write
/// their LE bytes, so `view()` is two slice borrows with no serialization
/// and no layout assumption about native `Part` or `(i32, i32)`.
#[derive(Default)]
pub(crate) struct TileGeomBuf { kind: Option<GeomKind>, parts: Vec<[u8; 4]>, points: Vec<[u8; 8]> }
```

Grammar, with `GeomError` naming the violation. The structural rules are
enforced by `TileGeomBuf` builders and by `GeomView::parse` (which every
record read goes through); the winding rule is a construction invariant
only (see below).

- Coordinates: every `x` and `y` in `COORD_MIN..=COORD_MAX`, with
  `COORD_MAX = (1 << 30) - 1` and `COORD_MIN = -COORD_MAX`, so every
  successive delta the MVT encoder computes fits `i32` (today's producers
  stay inside the buffered tile, `-128..=4224`; the bound is the encoder's
  arithmetic safety margin, not a geometry rule).
- Vertex count per part: `1..=Part::MAX_VERTICES`; total points and parts
  bounded by the `u32` header fields.
- Point: exactly one part of length 1, flags 0. No multipoint.
- Line: one or more parts, each length >= 2, no two consecutive equal
  points, flag bits 0..=1 (the two `LineEnds` bits); `first == last` is
  allowed (closed ways keep their closing point, unlike rings). Reserved
  bits are zero.
- Polygon: one or more components, each one `Outer` part followed by zero
  or more `Hole` parts; every ring length >= 3, stored without its closing
  point, no consecutive equal points; at most `MAX_FEATURE_RINGS` rings per
  component; bit 1 zero.
- Parts consume exactly the point count.
- Winding (construction only): a ring's shoelace sign is never opposite its
  role (outer positive, renders clockwise in y-down; hole negative). Zero
  area is allowed, because the encoder emits zero-area rings today and
  rejecting them would break brick 2's byte identity. `push_ring` orients
  by role exactly as `localize` does today, so the sign holds by
  construction; it is a `debug_assert` in `push_ring` and a test property,
  not a read-time check. Read-time parse does not compute areas (section
  4.5 explains the cost reason), so a wrong-sign ring is not a run failure
  any more than it is at HEAD; there is no behaviour change here.

Normalization at construction reproduces the encoder cleanup exactly, so
MVT output for a given feature order is byte-identical to HEAD:

```rust
impl TileGeomBuf {
    pub(crate) fn clear(&mut self);
    pub(crate) fn point(&mut self, p: TilePoint);
    /// Consecutive-duplicate removal as `encode_linestring`; returns false
    /// and leaves the buffer unchanged when fewer than 2 distinct points remain.
    pub(crate) fn push_line(&mut self, pts: impl IntoIterator<Item = TilePoint>, ends: LineEnds) -> bool;
    /// `pts` closed (first == last) as `localize` builds it. Applies
    /// `encode_polygon_ring`: ignore under 4, drop closing slot, keep the
    /// first point, drop each point equal to its predecessor, discard when
    /// fewer than 3 points remain. Discarding an Outer marks the component
    /// dead: later Holes until the next Outer are discarded too
    /// (`ComponentState`), so a hole cannot migrate to another outer.
    pub(crate) fn push_ring(&mut self, role: RingRole, pts: &[TilePoint]) -> bool;
    pub(crate) fn view(&self) -> GeomView<'_>;
    pub(crate) fn is_empty(&self) -> bool;
}

impl<'a> GeomView<'a> {
    pub(crate) fn parse(kind: GeomKind, parts: &'a [[u8; 4]], points: &'a [[u8; 8]]) -> Result<Self, GeomError>;
    pub(crate) fn kind(self) -> GeomKind;
    pub(crate) fn parts(self) -> impl Iterator<Item = (Part, PointsView<'a>)>;
    pub(crate) fn components(self) -> impl Iterator<Item = PolygonComponent<'a>>; // Polygon only
    pub(crate) fn first_point(self) -> TilePoint;
    pub(crate) fn last_point(self) -> TilePoint;
}
```

Today's producers never reach the dead-outer case (rings come from
`ring_is_valid`, simplification or normalization, and the convex admit);
the rule exists so the type, not an emit-site invariant, decides it. It is
a deliberate departure from the legacy encoder, which would have emitted
the surviving holes after the previous outer; byte-equivalence tests are
therefore restricted to producer-valid inputs (every component's outer
survives), and the dead-outer case is pinned by its own test.

Builders `debug_assert` the coordinate bound; a release build that
violated it is caught at sort admission (section 4.5), never in the
encoder.

`TilePolygonRef<'a>` is the engine's sink argument: a `GeomView` of kind
Polygon built over `IntEmitScratch.tile_geom: TileGeomBuf`.

### 4.2 Engine (`geometry/poly`)

- `IntEmitScratch` loses `tile_points`, `tile_ranges`, `geom_buf`; gains
  `tile_geom: TileGeomBuf`.
- `localize(Encodable, origin, &mut TileGeomBuf)` pushes the outer then
  holes through `push_ring` with the translated, closed, role-oriented
  points (today's `append_translated_ring` arithmetic, unchanged).
- `emit_full_tile` builds the fixed square through `push_ring(Outer, ..)`
  in today's start vertex and direction. Moves into `cell.rs`'s sibling
  `frame/full.rs`; `geometry/poly/encode.rs` is deleted.
- `pub(crate) type PyramidSink<'a> = &'a mut dyn FnMut(TileAddr, GeomView<'_>, PyramidEmitKind);`
- Ocean input uses `geometry::poly::polygon::SourcePolygonView<'a>`
  (explicit `outer: &'a Contour`, `holes: &'a [Contour]`, plus the space
  tag) instead of implementing the sealed trait; `view_sealed` drops the
  `OceanSource` impl and `Polygon::copy_from_view` takes the new view.

### 4.3 Polygon policy (`geometry/poly/policy.rs`, new)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Simplify { None, Dp { tol: ExtentUnits }, Vw { area_2x: Area2x } }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ZoomPolicy {
    pub simplify: Simplify,
    pub min_area: Area,
    /// Second DP pass at WINDOW_DP_TOL over pinned window runs.
    pub thin_window: bool,
    /// Hole-free convex rings above min area skip normalization.
    pub convex_fast_path: bool,
}

pub(crate) trait PolygonPolicy: Sync { fn at(&self, z: u8) -> ZoomPolicy; }
```

`PyramidParams` replaces `dp_tol`, `min_area` and `simplifier` with
`policy: &'a dyn PolygonPolicy`. `emit_cell` reads one `ZoomPolicy` per
cell: `Simplify::Dp` runs `simplify_pinned_dp(tol)`, `Simplify::Vw` runs
`simplify_pinned_vw(area_2x)`, `None` runs neither; `thin_window` and
`convex_fast_path` replace the `dp_tol > WINDOW_DP_TOL` and `dp_tol > 0`
tests. The four fields are independent: `thin_window` with
`Simplify::None` is legal and runs the window pass alone (no current policy
selects it; `OsmPolygonPolicy` cannot, since its `None` arises only at
`tol == 0`). `vw_area_threshold` is deleted, which removes the
`ocean::OCEAN_VW_AREA_2X` import. Byte identity is by construction:

- `OsmPolygonPolicy { min_area: MinAreaPolicy, tol_scale: f64 }` in
  `emit.rs`: at z14 `{ None, Area::ZERO, false, false }`; below, with
  `tol = round(RENDER_PX * tol_scale).max(0)`:
  `{ Dp{tol}, min_area.at(z), tol > 2, tol > 0 }` (when `tol == 0`,
  `simplify` is `None`).
- `OceanPolicy` in `ocean/policy.rs` beside `OCEAN_POLICY_VERSION`, every
  zoom: `{ Vw{ OCEAN_VW_AREA_2X }, MIN_POLY_AREA_AREA, true, true }`, with
  the comment that ocean deliberately runs window DP in VW mode (formerly
  an implicit consequence of `dp_tol` 16 > 2). `OCEAN_DP_TOL_PX` is
  deleted (its only remaining meaning was the sign and the `> 2` test).
  A unit test asserts `OceanPolicy.at(z)` for z0..=14 equals the literal
  value, so editing it without the version bump fails beside the version.

Per-layer facts move to the Shortbread layer table (`shortbread/mod.rs`
`LayerSpec`, built by `define_layers!`):

```rust
pub(crate) enum MinAreaPolicy { Standard, Exempt }
// LayerSpec gains:
keep_subpixel_lines: bool,      // Boundaries, Streets
polygon_min_area: MinAreaPolicy // Exempt: StreetPolygons, Bridges
```

with `Layer::keeps_subpixel_lines()` and `Layer::polygon_min_area()`.
`emit_line_feature`'s `matches!` and `polygon_min_area`'s layer test read
these. The bridge ruling, recorded as a doc comment on `MinAreaPolicy`:
the start-zoom rule (`polygon_z_start_base`, bbox diagonal under one
rendered pixel, every layer) and the area rule are different tests; the
exemption keeps thin long street polygons and bridges that clear the
extent test, and every layer keeps the canonical start rule so the layer
root choice is unchanged. Intended, output neutral, applies to ways and
relation components alike.

`MinAreaPolicy::at(z)`: `Exempt` gives `Area::ZERO`; `Standard` gives
`MIN_POLY_AREA_AREA` below z14 and zero at z14.

### 4.4 Sort payload (`wire_format.rs`)

```text
u64   feature id (LE)
u8    kind (1 point, 2 line, 3 polygon)
u32   part count (LE)
u32   point count (LE)
u32[] part words (LE)        Part::raw
(i32 x, i32 y)[] points (LE) absolute tile-local
u8    attribute count
attrs                         unchanged
```

`FeatureRecord<'a> { id, geom: GeomView<'a>, attrs: RecordAttrs<'a> }`;
`FeatureRecord::read` checks the header arithmetic (checked multiply,
`split_at_checked`), then `GeomView::parse` (structural grammar and
coordinate bound, no areas), then walks the attributes. Line endpoint
flags are part of the record: they are set by position on every clipped
or unclipped piece at every zoom, z14 included where the merger does not
run, so they are deterministic and they take part in the tie order. Producers write through
`append_feature(buf, id, GeomView, attrs_bytes) -> Range<usize>` and
`encode_feature(id, GeomView, attrs_bytes) -> Box<[u8]>`;
`FeatureRecordSink::push_feature(key, id, GeomView<'_>, attrs)`.
`CHECKPOINT_VERSION` 14 -> 15 with the doc line "typed geometry payload and
logical tie order".

### 4.5 Record order (`sort/order.rs`, new)

```rust
pub trait RecordOrder: Copy + Send + Sync + 'static {
    const TAG: u8;                                  // persisted in chunk headers
    fn prefix(data: &[u8]) -> u64;                  // consistent pre-filter
    fn cmp(a: &[u8], b: &[u8]) -> Ordering;         // total on valid records
    fn validate(data: &[u8]) -> Result<(), RecordInvalid>;
}
pub struct ByteOrder;      // TAG 0: lexicographic bytes, prefix = BE first 8; opaque users
pub(crate) struct FeatureOrder; // TAG 1: the pipeline
```

`RecordOrder` and `ByteOrder` are `pub` because `sort` is a public module
(`lib.rs` `pub mod sort`, used by `crates/cli` and the lib integration
tests) and its public types gain the order parameter; `FeatureOrder` stays
`pub(crate)` with the payload codec it reads, and public sort entry points
that the pipeline does not use default to `ByteOrder`.

`FeatureOrder::cmp`, lexicographic over HEAD's field order with each field
compared as its logical value:

1. id as its little-endian byte sequence (`prefix` =
   `u64::from_be_bytes(first 8)`, which on the LE-written id makes `u64`
   comparison equal LE-byte lex order) - the preserved cross-feature paint
   order;
2. kind discriminant;
3. part count as `u32` (numeric; HEAD compared the word count's LE bytes,
   low byte first), then part words in sequence as `u32`;
4. points in sequence as signed `(x, y)`;
5. attribute bytes, lexicographic, shorter prefix first.

Validation happens once, at admission, and checked status is positional,
not carried as a flag: `ChunkReader::read_record_into` and
`SortPartitionReader::open_slices` call `validate` on every record they
materialize, tie or not, and fail the run on error (no per-pair fallback
to byte order, which would break transitivity). Records skipped by
`next_header_discard_payload` are never compared or assembled and are not
validated. Producer writes are built by `TileGeomBuf` and checked in debug.
`validate` is `FeatureRecord::read` minus the views: header arithmetic,
part words (count, reserved bits, ring sequence, cap), point count sum,
coordinate bound, and the attribute walk. It computes no areas: winding is
a construction invariant (4.1), and comparator totality needs only the
structure. The cost is O(parts + points) integer compares per
materialized record, on the order of the 1.4 GB denmark payload; the sort
phase gets its own bound in section 5. Inside the store, `O::cmp` reads
admitted records through unchecked-offset accessors that index only
fields `validate` has proven present, and assembly's
`FeatureRecord::read` re-derives the views with header arithmetic and
part parsing but skips the per-point coordinate scan
(`FeatureRecord::read_admitted`). Equal under `FeatureOrder` implies
byte-identical records.

The order is a type parameter of the sort store: `SortWriter<O>`,
`ChunkSink<O>` spills, writer finish, resume, `SortPartitionReader<O>`,
`merge_before`, `sort_records_total::<O>`, `sort_payload_records_total::<O>`.
`record_cmp` becomes `O::cmp` after the key. The reader's payload-order
regression check (`sort chunk payload order regressed`) uses `O::cmp`.

The order tag is in every chunk file, both layouts:

- Multi-section: the magic's last byte becomes the order generation,
  `b'1' + O::TAG` (`ELVGSRT1`/`ELVGSRL1`/`ELVGSRS1` for `ByteOrder`,
  `ELVGSRT2`/`ELVGSRL2`/`ELVGSRS2` for `FeatureOrder`). The rest of the
  layout, header end `12 + 16 * count` and the section table, is unchanged.
  A pre-spec pipeline chunk carries the `ByteOrder` magic and is refused by
  a `FeatureOrder` reader.
- Whole-partition: gains an 8-byte magic `ELVGSW<c><o>` (`c` the
  compression letter `T`/`L`/`S`, `o` the same order byte) written outside
  any compression frame, before the plain `u32` record count or before the
  compressed frame (which still holds its count). A file without the magic
  is refused as a pre-spec chunk. The plain data base moves from 4 to 12;
  the literal `4` in source slicing and the fixture extents
  (`SortPartitionSource::whole(path, 13)` and `39`) become a named
  `WHOLE_CHUNK_HEADER_LEN` and are recomputed from it.

`SortReader::from_dir::<O>`, resume, and every slice open refuse a file
whose order byte is not `O::TAG` or whose compression letter disagrees
(typed error naming both tags). Compressed sliced reads still reopen the
frame and skip by record count; plain sliced reads offset from
`WHOLE_CHUNK_HEADER_LEN` or the section offset. The sort tests that use
arbitrary short payloads use `ByteOrder`.

### 4.6 Assembly model (`tile_model/`)

`LayerBuilder` and `Feature { geometry: Vec<u32>, tags: Vec<(u32,u32)> }`
are replaced:

```rust
pub(crate) struct LayerModel<'r> {
    layer: Layer,
    features: Vec<ModelFeature>,           // placement order
    sources: Vec<GeomView<'r>>,            // merged members, in member order
    owned: Vec<TileGeomBuf>,               // line-merger and split outputs
    groups: AttrGroups<'r>,                // tile-local interned ordered attr tuples
}
pub(crate) struct ModelFeature { id: Option<u64>, kind: GeomKind, group: GroupId, geom: ModelGeom }
pub(crate) enum ModelGeom { Sources(Range<u32>), Owned(u32) }
pub(crate) struct AttrGroups<'r> {
    tuples: Vec<Range<u32>>, attrs: Vec<(AttrKey, ModelValue<'r>)>,
    index: FxHashMap<TupleKey, GroupId>,   // decoded tuple identity
    by_bytes: FxHashMap<&'r [u8], GroupId>, // cache: exact attribute bytes
    values: ValueTable<'r>,               // borrowed strings, typed scalars
}
pub(crate) enum ModelValue<'r> { Str(&'r str), Int(i64), Bool(bool), Float(f64) }
```

Group identity is the decoded ordered tuple, not raw bytes, because an
inline string and an interned kind decode equal (the inline-kind decoder
fixture in `wire_format.rs`). This matches HEAD, whose merge compares
per-layer interned value indices. `AttrGroups::intern` first probes
`by_bytes`; on a miss it decodes, hashes the tuple (`TupleKey`: keys,
strings by content, floats by bits) into `index`, and records the bytes in
`by_bytes` pointing at the resulting group. Byte-equal attributes are
therefore one hash probe; byte-unequal encodings of one tuple still meet
in `index`.

`compile_layer(layer, records: impl Iterator<Item = FeatureRecord<'r>>, zoom)`:

1. Read records in sort order. Points and `Layer::Ocean` features become
   singletons with their ids. Other features group linearly by
   `(kind, GroupId)` keeping first-member position and member order, across
   paint ranks exactly as today.
2. A group of one keeps its id; a group of two or more clears it, even if
   line dedup later leaves one part.
3. Below z14, each Line group feeds its parts (views plus `LineEnds`) to
   the line merger in member order; the result is an `Owned` geometry. At
   z14, Line groups whose any part exceeds `MAX_LINE_VERTICES` split each
   part independently with `segment_pieces` (today's shared-vertex cuts),
   order and direction kept; otherwise they stay `Sources`.
4. Polygon groups stay `Sources`: concatenation of complete components.

Source layout. Members of one group can interleave with other groups in
sort order (`A, B, A`), while `Sources(Range<u32>)` needs each feature's
members contiguous. `compile_layer` is two passes over the records: pass 1
assigns each record its feature (a new feature at the first member of each
`(kind, GroupId)`, in record order) and counts members per feature; pass 2
writes each record's view into `sources` at its feature's running offset
(a stable counting sort by feature index). Feature placement is first-member
order and member order within a feature is record order, exactly as
HEAD's stable sort and survivor-at-first-position give. Test
`interleaved_groups_keep_placement_and_member_order` pins `A1, B1, A2, B2,
A3` to features `[A: A1 A2 A3, B: B1 B2]` in that order.

The merge step's former guarantees are now types: there is no empty
geometry (a feature with no parts cannot be constructed), no tombstone, no
emit-site invariant.

### 4.7 Line merger (`geometry/line_merge.rs`)

```rust
pub(crate) struct LinePart<'a> { points: PointsView<'a>, ends: LineEnds }
pub(crate) fn merge_line_parts(parts: &[LinePart<'_>], buf: &mut LineMergeBuffers, out: &mut TileGeomBuf);
```

- Input canonicalization (brick 3): copy parts into directed sequences,
  sort them lexicographically by points (then by flags) before
  reverse-equivalent dedup and before index assignment, so dedup keeps the
  least directed sequence and the output is a function of the input
  multiset.
- Boundary protection: a node is protected iff any incident endpoint
  carries the on-bound flag; flags are OR-combined per node before dedup
  (swapping start and end when a sequence is reversed). Protected nodes
  seed chain starts and stop continuation, as `on_clip_boundary` does
  today. Cap-generated endpoints stay out of the join graph.
  `on_clip_boundary` and `CLIP_BOUNDARY_LO/HI` are deleted.
- `check_merge` reference: selects the least supplied directed sequence in
  each reverse class, then splits; a singleton whose reverse was not
  supplied keeps its direction; forbidden joins are checked against the
  input flags.

The flag is set by `geometry/line/tile.rs` `localize_piece`, which receives
the cell, on the final localized endpoints after rounding and consecutive
dedup, on both the bbox-inside path and the clipped path: endpoint `x` or
`y` equal to `-TILE_BUFFER_I32` or `TILE_EXTENT_I32 + TILE_BUFFER_I32`.
That is today's predicate, evaluated where the rect is known; the two
constants are `geometry::poly::space` re-exports of the very
`geometry::tiles::grid::BUFFER_UNITS` and `EXTENT` that
`CLIP_BOUNDARY_LO/HI` use, so the bound is the same by name, not by
coincidence of value. Flags are set at every zoom, including z14.

### 4.8 Encoders

- `mvt/mod.rs`: `encode_tile_into(buf, &[&LayerModel], &mut EncodeScratch)`.
  Keys: the precomputed alphabetical order of `AttrKey::ALL`
  (`const ALPHABETICAL: [AttrKey; N]`, tested equal to sorting names)
  filtered to present keys. Values: `ValueTable` sorted by today's
  `value_sort_key`. Tag pairs in record attribute order. Geometry: a
  running cursor starts at zero per feature and carries across source views
  and parts; MoveTo/LineTo/ClosePath from the typed parts. Message lengths
  are computed in a sizing pass that runs the same cursor (the first
  MoveTo of each later view is sized against its real predecessor), then
  features are written in place into the tile buffer: no packed, feature or
  layer staging buffer. Field order and the explicit id field (including
  zero) are unchanged. `encode_point`, `encode_linestring`,
  `encode_polygon`, `encode_polygon_ranges` are deleted; the literal-word
  tests move to an encoder test over `TileGeomBuf` inputs and keep their
  expected words.
- `mlt.rs`: builds `geo_types` from `GeomView` components (outer plus
  ordered holes) and lines; no `group_rings`, no `parse_paths`,
  `MltEncodeError::GeometryDecode` deleted. The two fixtures feeding
  arbitrary command input (`polygon_grouping_uses_first_nonzero_winding`,
  `lone_zero_area_ring_encodes_as_a_degenerate_polygon`) move to
  `tile_detail` reader-side tests, where winding classification remains.
  A producer-side round trip of a multipolygon with holes is added.
- `tile_model/commands.rs` stays the one command decoder, used by readers
  only. `tile_model/merge.rs` is deleted.

### 4.9 Dependency direction after the spec

`geometry` imports none of `mvt`, `tile_model`, `wire_format` or
`ocean`. Its remaining crate imports are the ones section 2 lists and this
spec leaves alone (`tiling`; `telemetry`, `shortbread` and `node_index`
from `geometry/multipolygon`, see stopping rule; `test_support` in tests).
`tile_model`, `wire_format`, `mvt`, `mlt`, `emit`, `ocean` import
`geometry::tile_geom`. A textlint in `brokkr.d/lints.toml`,
`geometry-imports-no-encoders`, forbids `crate::mvt`, `crate::tile_model`,
`crate::wire_format` and `crate::ocean` under `crates/lib/src/geometry/`;
it lands in brick 2, when the last of those imports goes, while this
section describes the state after brick 4b.

## 5. Baselines

Host plantasjen, denmark locations, default tilegen block, at `400adf35`:
`brokkr bench tilegen --dataset denmark --variant locations` run
`cac9f163`, 11107.643 ms (fastest of 3); assemble phase 1665 ms;
`sort_record_bytes` 1,375,219,473; `peak_rss_kb` 2,179,440. Hotpath
`d3912537`: `add_sort_record` 3.53 s, `merge_same_attr_geometries` 2.88 s,
`mvt::encode_tile_into` 1.94 s. No `--alloc` run exists at `400adf3`;
brick 0 records one. World ocean artifact build: about 5m21s to 5m28s
(`reference/performance.md`).

Acceptance bound for every brick: wall time, peak RSS and allocated bytes
within 5% of the previous brick's commit AND within 5% of `400adf3`
(performance.md reading rules, fastest of three), so per-brick drift cannot
compound. Brick 4a additionally holds the sort phase within 5% of brick 3,
since admission validation (4.5) is new work there. Brick 4b claims an
assemble-phase win: proceed/keep threshold is assemble phase time no worse
than both brick 3 and brick 4a, total wall within the bound; the expected
direction is down (the per-feature copy and staging buffers are gone).

Benchmark arms and the ocean artifact: the artifact key carries
`OCEAN_POLICY_VERSION`, so a binary from before brick 4a refuses the v11
artifact and a brick-4a binary refuses v10. Every comparison against a
pre-4a brick therefore uses that brick's bench run stored at its landing
(taken with its own artifact), never a re-run after the artifact rotates.

## 6. Bricks

Every brick ends green on `brokkr check` (both sweeps, default and `mlt`)
and `elivagar verify` of a fresh denmark build. Commit first, then
benchmark, then record hash-anchored numbers in `reference/performance.md`.
Each brick lists its commands in order with the expected verdict of each;
the block below defines the spellings (`<H>` is the brick's commit, `<P>`
the previous brick's, `<N>` the brick number).

```
C1  brokkr check
C2  brokkr check --features mlt
C3  brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark --variant locations
C4  brokkr run elivagar-devkit -- archive --dataset denmark --variant locations
C5  brokkr run elivagar -- verify <archive>
C6  brokkr run elivagar-corpus -- check --dataset denmark --variant locations
C7  brokkr run elivagar-corpus -- regress --dataset denmark --variant locations --commit <H> --against-commit <P> --raw-exact
C8  brokkr run elivagar-corpus -- regress --dataset denmark --variant locations --commit <H> --against-commit <P>
C9  node scripts/validate/earcut-oracle.mjs <archive> all
C10 node scripts/validate/ring-cap-census.mjs <archive> all
C11 node scripts/validate/boundary-line-oracle.mjs <archive>
C12 brokkr bench tilegen --dataset denmark --variant locations
C13 brokkr bench --alloc tilegen --dataset denmark --variant locations
O1  cp data/ocean-tiles.pmtiles data/ocean-tiles-pre-brick<N>.pmtiles
O2  brokkr run --with elivagar elivagar-devkit -- ocean-build
O3  brokkr run elivagar-corpus -- regress --file data/ocean-tiles.pmtiles --against data/ocean-tiles-pre-brick<N>.pmtiles
```

The ocean comparand: `ocean-build` publishes at the same path and its
retention link (section 2) survives only one rebuild per version, key and
day, so a retried build would overwrite it. O1 copies the outgoing artifact
to a name outside the retention scheme, which retention never touches; O3
compares against that copy. Delete the copies once the brick lands.

### Brick 0 - allocation baseline and human-check tiles

Run C13 at `400adf3` and record it in `reference/performance.md`. Select
and write into this spec's brick 4a human check the concrete tile ids it
uses: two z14 denmark tiles where one named street (same `name`, one OSM
way or relation) has two or more separate paths in the tile, found with
`node scripts/validate/layer-census.mjs <archive> 14 <x> <y> streets`; one
z10 and one z14 tile with overlapping land-use polygons; three z5 to z8
tiles on the Norwegian coast. No code.

### Brick 1 - polygon policy type (output neutral)

Section 4.3: `Simplify`, `ZoomPolicy`, `PolygonPolicy`,
`OsmPolygonPolicy`, `OceanPolicy`, `MinAreaPolicy`, the two `LayerSpec`
fields, `PyramidParams.policy`, `emit_cell` reading one `ZoomPolicy`,
`vw_area_threshold` and `OCEAN_DP_TOL_PX` deleted, the emit/ocean
`PyramidParams` blocks deduplicated into one `osm_pyramid_params` helper
used by both polygon emitters. Pyramid tests build policies instead of
closures.

New unit tests: `osm_policy_matches_legacy_closures` (for every z in
0..=14, every layer, tol_scale in {0.1, 0.5, 1.0, 2.5, 10.0}: the policy
equals what the deleted `polygon_min_area` / `polygon_dp_tol` closures and
the `dp_tol > WINDOW_DP_TOL` / `dp_tol > 0` gates select, computed by
verbatim copies of them kept in the test module, since the originals are
gone), `ocean_policy_is_pinned`. No version bump.

Gates, in order: C1 and C2 pass (`crates/lib/tests/ocean_policy_golden.rs`
unchanged and passing); C3; C7 against `400adf3` exit 0; C6 exit 0; C12
and C13 within bound.

### Brick 2 - typed sink and `geometry::tile_geom` (byte identical)

Section 4.1 and 4.2 in full, plus `consumer_limits` moved into
`tile_geom`. The sink passes `GeomView`; `emit.rs` and `ocean/emit.rs`
sinks, still on the old payload, encode the view to words through a
temporary `mvt::encode_view_words(GeomView, &mut Vec<u32>)` that brick 4b
deletes (it is the old encoder rules applied to already
normalized parts, so it emits the same words). Lines and points build
`TileGeomBuf` and go through the same function. Delete `poly/encode.rs`,
the sealed `OceanSource` impl (ocean uses `SourcePolygonView`), and the
geometry-to-`mvt`, -`tile_model` and -`ocean` imports; add the textlint.

New `tile_geom` tests: `ring_normalization_matches_encoder`, a property
test over seeded random producer-valid inputs (closed, role-oriented rings
with consecutive duplicates, zero-area rings included, every component's
outer surviving, coordinates in the buffered tile) comparing
`encode_view_words` to the deleted `encode_polygon_ranges` copied into the
test module; `dead_outer_discards_its_holes` pinning the one deliberate
divergence; `zero_area_ring_is_kept` (`(0,0) (1,0) (2,0) (0,0)` encodes as
at HEAD); `coordinate_bound_is_enforced` and `reserved_part_bits_rejected`
for `GeomView::parse`; `line_normalization_matches_encoder`;
`full_tile_square_words_are_unchanged`. Because the polygon engine changed
hands, the world ocean artifact is gated too. No version bump (bytes
identical).

Gates, in order: C1 and C2 pass; C3; C7 against brick 1 exit 0; C6 exit 0;
C9 on the archive exit 0 (0 over threshold, 0 misattached; the encoding
handoff changed, so earcut gates by the cross-module rule even with bytes
equal); O1, O2, then O3 with `--raw-exact` exit 0; C12 and C13 within
bound.

### Brick 3 - order-independent line merger (intended output change)

Section 4.7 canonicalization and the `check_merge` reference change only
(flags still come from position; the payload is unchanged). New tests:
`merge_output_is_independent_of_segment_order` (all permutations of a
6-segment junction fixture), `reverse_class_keeps_least_direction`, the
6001-vertex path plus its reverse with the larger direction first (debug
build must not panic and edges are conserved).

Edge conservation is gated over the whole archive, not sampled. The brick
adds `scripts/validate/line-edge-diff.mjs <a.pmtiles> <b.pmtiles>`:
decoding both archives the way MapLibre does (`@mapbox/vector-tile`), for
every tile and every line layer it groups line features by their decoded
attribute tuple and compares the multiset of undirected edges (unordered
vertex pairs, with multiplicity) per group, reporting groups whose
multisets differ and exiting 1 on any. The merger may legitimately
re-partition and re-direct paths, change which feature id survives, and
collapse a line with its reverse (`dedup_parallel_segments`); the last
removes an edge's second copy, so before comparing, each group's multiset
is reduced to a set when, and only when, both archives ran the merger on
that zoom (below z14). The defect category, an edge present on one side
and absent on the other, is categorical with zero base rate on a correct
re-partition. Calibration before it gates, per the oracle discipline:
(a) it fires on a mutated copy of the brick-2 archive with one line edge
removed and on one with an edge duplicated at z14; (b) it clears on brick 2
against a second build of brick 2, and on a fixture archive pair encoding
the same edge set as two different path partitions; (c) the null case, a
correct build, scores 0 by construction since the merger's input multiset
per group is unchanged by this brick. Until (a) to (c) are recorded in the
script's header comment it is advisory and brick 3 does not land.

Gates, in order: C1 and C2 pass; C3; C6 exits 1 with changed tiles
confined to line layers below z14; C8 against brick 2: zero changes
outside line layers, zero tiles or features added or removed, every structural entry a
line component re-partition; `line-edge-diff.mjs` of the brick-3 archive
against the brick-2 archive exit 0; C11 duplicate categories 0; `brokkr run
elivagar-corpus -- render` of the five largest changed tiles for the
human look; then `bless --dataset denmark --variant locations --rotate` in
the landing commit and C6 exit 0. Ocean bytes unaffected (ocean lines do
not exist; ocean is excluded from merging), so no O-commands. C12 and C13
within bound.

Documents in the brick-3 commit: the `CHANGELOG.md` Unreleased entry for
the order-independent merger, and any `reference/` wording on line-merge
determinism.

### Brick 4a - typed payload, logical order, line flags (intended order change)

Sections 4.4 and 4.5 in full, plus line boundary flags set in
`localize_piece` (4.7, last paragraph) and carried in the payload. The
merger still reads position through `on_clip_boundary` in this brick,
because the owned `Feature` words it consumes cannot carry flags; it
switches to the flags in brick 4b. Assembly keeps the
old owned model: `add_sort_record` reads a `FeatureRecord`, encodes its
`GeomView` to words with `mvt::encode_view_words`, and fills the existing
`Feature`; `tile_model/merge.rs`, `LayerBuilder` and both encoders are
untouched, so every output difference in this brick comes from record
order alone. `CHECKPOINT_VERSION` 15. `OCEAN_POLICY_VERSION` 11 with the
doc entry: "typed payload and logical tie order; ocean features with equal
key and id may reorder inside a tile".

Intended output change, named. Inside one `(tile, layer, paint_rank)`,
records with equal id and kind now order by part count numerically, then
part words, then points, then attributes, instead of by the raw payload
bytes (word count as LE bytes, MVT words, attributes). Cases and
consequences:

- Equal id, kind and attributes (pieces of one feature): the order of
  complete components inside a merged feature, the order of separate z14
  paths, and therefore which of a feature's pieces OpenLayers or MapLibre
  picks first for label placement.
- Equal id and kind, different attributes: two separately rendered
  features whose first members swap swap their placement, so their paint
  order inside the paint rank can change. HEAD's field order is kept
  (geometry before attributes, section 3) so this arises only where the
  geometry tie itself changes. Brick 4a emits a sidecar counter
  `assemble_equal_id_cross_group_ties` (adjacent records of one layer with
  equal id and kind in different attribute groups) so the denmark run
  states how often it happens; the value is recorded in
  `reference/performance.md`, and if nonzero, three such tiles are added
  to the human check.
- Ocean: ocean features are not merged, ids repeat (`FULL_FILL_FEATURE_ID`,
  per-piece synthetic ids) and attributes are equal, so equal-id ocean
  records now order by geometry as separate features. All ocean features
  share one fill, so paint order among them is not visible.

Cross-feature order (different ids) is unchanged. Semantic `regress`
erases feature order and cannot see any of the above; the order
guarantees are gated by the unit tests below, not by regress.

New tests: `feature_order_preserves_le_id_order` (ids 12 and 2562),
`feature_order_ties_by_geometry` (the x=127 versus x=384 z14 street
fixture: 127 first), `feature_order_geometry_before_attrs` (two records,
equal id and kind, different attribute groups: their relative order is
decided by geometry and their assembled features keep that placement),
`feature_order_part_count_is_numeric` (counts 1 and 256),
`order_tag_refuses_foreign_store` (multi and whole layouts, plain and
compressed, both directions of `ByteOrder`/`FeatureOrder`, and a pre-spec
whole file with no magic), `sliced_reads_honour_header_len` (plain and
compressed sliced reads after the header change),
`malformed_record_fails_before_compare` (bad part bits, point count
mismatch, out-of-bound coordinate, malformed attributes),
`line_flags_match_on_clip_boundary` (every localized piece endpoint: flag
equals the deleted predicate, copied into the test).

Gates, in order:

1. C1 and C2 pass.
2. O1; O2 builds the v11 artifact; O3 (semantic) exit 0 with zero moved
   and zero structural. Not `--raw-exact`: equal-id ocean records reorder.
3. C3 with the v11 artifact; C8 against brick 3 exit 0 with zero moved and
   zero structural (the canonical hash absorbs complete-component and
   feature order). This is the content verdict.
4. C6: the one expected outcome is exit 2 naming the ocean policy version
   in the contract. Any other refusal or exit is a failure. Then `bless
   --dataset denmark --variant locations --rotate` in the landing commit,
   adjudicated on the corpus git diff (contract field and render
   staleness only), and C6 again exit 0.
5. C5 0 errors; C9 0 over threshold and 0 misattached; C10 0 over cap;
   C11 duplicate categories 0; `ring-grouping-oracle.mjs` byte match with
   `brokkr run elivagar-corpus -- rings` (ring order changed).
6. Human check in a MapLibre viewer on the brick-4a denmark archive, on
   the tiles brick 0 recorded: the two multi-path z14 street tiles, correct
   is the street label present (its position among the street's own
   pieces may differ); the z10 and z14 land-use tiles, correct is
   identical fills. Ocean: the three z5 to z8 Norwegian coast tiles on an
   artifact-active norway build (`brokkr run --with elivagar
   elivagar-devkit -- tilegen --dataset norway --variant locations`),
   correct is no seams or wedges.
7. C12 and C13 against the stored brick-3 runs (section 5), sort phase
   bound included.

Documents in the brick-4a commit: `CHANGELOG.md` Unreleased entry for the
order change, `reference/cli.md` ocean policy history v11,
`reference/coordinates.md` boundary flags.

### Brick 4b - borrowed model and encoders (byte identical to 4a)

Sections 4.6 and 4.8 in full, and 4.7's `merge_line_parts` over
`LinePart` views with protection read from the carried flags;
`on_clip_boundary` and `CLIP_BOUNDARY_LO/HI` are deleted (byte identity
holds because brick 4a's `line_flags_match_on_clip_boundary` proved the
flags equal the predicate). `mvt::encode_view_words`, `tile_model/merge.rs`,
`add_sort_record`, `LayerBuilder`, `Feature` and the 72-byte size pin are
deleted; `prepare_tile_layers` becomes `compile_tile(&PendingTile) ->
[Option<LayerModel>; LAYER_COUNT]`, still the one stage both encoders
consume, with the ocean exclusion comment kept verbatim. Artifact splice
logic in `encode_tile_mvt` is unchanged in order: survival on OSM content
first, computed-ocean refusal, ocean field appended last. No version bump.

New tests: MVT literal-word and conformance fixtures over `TileGeomBuf`,
`merged_view_cursor_sizing` (sizing pass equals written length when a
later view's first MoveTo rebases to a longer varint),
`interleaved_groups_keep_placement_and_member_order`,
`inline_and_interned_kind_share_a_group`, `mvt_mlt_semantics` and the
producer-side MLT multipolygon round trip in the `mlt` sweep.

Gates, in order: C1 and C2 pass; C3; C7 against brick 4a exit 0 (MVT bytes
identical: same records in the same order, same encoding rules); C6 exit 0
(no rotation); C9 exit 0; O1, O2, then O3 with `--raw-exact` exit 0; C12
and C13 against brick 4a and the stored brick-3 run, assemble threshold in
section 5. If assemble is slower than brick 3 or brick 4a, the brick is
reverted.

Documents in the brick-4b commit: `AGENTS.md` module list (`tile_model/`
loses "geometry command codec" except the reader decoder; `geometry/`
gains `tile_geom`), `reference/coordinates.md` (localize emits typed
geometry), `reference/rendering-postmortem.md` stale `mvt/decode.rs` and
`mvt/merge.rs` names reworded to the decoder role, `CHANGELOG.md` if the
assemble win is user-visible, `reference/performance.md` numbers. Remove
the three items from `notes/structural.md` and `notes/consolidations.md`.

Every brick records its own `reference/performance.md` numbers in its own
commit; documents never land alone.

## 7. Stopping rule and exclusions

- Out of scope: varint-delta payloads; shared attribute bundles across
  records (PERF-011); MLT's owned `mlt-core` object model (PERF-018);
  tile-bucket stores and full-fill subtrees (PERF-010, PERF-013); changing
  the line join rule itself (the boundary guard is preserved exactly).
- `geometry/multipolygon` imports of `telemetry::MULTIPOLYGON`,
  `shortbread::PolygonPointStrategy` and `node_index::LatLonE7` are not in
  the filed dependency item
  and remain; relation assembly is upstream of the tile-local handoff.
- Readers (`tile_detail`, `verify`, `svg`, `diag`, `inspect`, corpus crate)
  are untouched except for test fixtures moving in from MLT.
- No change to the polygon engine's geometry arithmetic, the overlay, the
  pyramid descent, the line clipper's cuts, or the PMTiles container.

## 8. Review disposition (R1, R2)

Folded: the zero-area ring case (grammar relaxed to "sign never opposite
the role", winding a construction invariant, not read-time); the
incomplete order change (geometry now precedes attributes as at HEAD, the
equal-id different-attribute and ocean cases named, numeric part count
named, new fixtures and a census counter); the byte-backed `GeomView`
versus native `TileGeomBuf` mismatch (the buffer stores wire form); chunk
layouts and the order tag in both of them, old-format refusal, slice
offsets; validation once at admission, structural only, with its cost
bounded; the coordinate bound against encoder delta overflow; the
decoded-tuple group index with a byte cache, HEAD's grouping confirmed as
decoded; interleaved group source layout; whole-archive edge conservation
for brick 3 with a calibrated oracle; brick 4 split into 4a (order) and
4b (model and encoders, byte identical); one expected corpus check outcome
per brick; ordered command lists with the `mlt` sweep and an explicit
brick-2 earcut gate; the ocean comparand and bench arms across the
artifact rotation; concrete human-check tiles chosen in brick 0;
cumulative performance bound; per-brick CHANGELOG; the boundary constants'
shared source and flags as record identity; the minor grammar, bit,
closed-line, multipoint, `from_be_bytes`, `thin_window`, dependency
sentence, legacy-closure copies and textlint timing items.

Rejected:

- R1 B3's premise that the previous ocean artifact is lost and must be
  rebuilt at the previous commit: `ocean/retention.rs` hard-links the
  outgoing artifact beside the new one before every `ocean-build`. What
  holds is the narrower risk that a retried build the same day replaces
  that link, which O1 now covers.
- R1's question whether `RecordOrder` should be `pub(crate)`: it must be
  public, because `sort` is a public module whose types gain the order
  parameter; 4.5 now says so.
- R1 B2's alternative of asserting that no producer emits equal-id,
  equal-kind records with different attributes: nothing at HEAD proves it,
  so the case is named and measured instead.
