# Structural

Shape and placement findings from the 2026-10-28 design hunt: axes that
should be types, and the moves, splits and rewrites, each with the payoff a
hunter claimed for it. Where a type proposal is the owner of a duplicated
decision it lives with that decision in `notes/consolidations.md`, not here.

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

# Run configuration and orchestration

## STR-008 - Fix the dependency edges that point the wrong way

- The geometry engine depends on the MVT encoder: `PyramidSink` receives
  encoded command streams (see STR-013, which removes it).

Reported by the pipeline, polygon-engine, archive-surface, coordinate-spaces,
encoding and Shortbread hunts.

---

# Geometry and coordinates

## STR-013 - Typed tile-local geometry instead of MVT command streams as the internal representation

The engine's output is an MVT command stream. In
`geometry/poly/frame/cell.rs`, `localize` writes tile-local rings into the
scratch buffers and encodes them with `mvt::encode_polygon_ranges`.
`emit_full_tile` synthesizes the full buffered square directly.
The real intermediate representation of the pipeline is therefore "a
`Vec<u32>` command stream plus a per-layer interning table", chosen at
emission, carried through the sort as raw bytes, decoded into
`mvt::Feature`, decoded again by the line merger and MLT, and re-encoded.
Consequences: nothing stops a Point-typed feature carrying LineTo or a
polygon with a 2-vertex ring; `merge_connected_lines` decodes to
`Vec<Vec<(i32,i32)>>`, merges and re-encodes (plus a debug decode);
`append_geometry` re-deltas streams to concatenate; MLT re-parses every
feature into `geo_types` and can fail per feature, aborting the run;
`merge_same_attr_geometries` uses empty geometry as a tombstone justified by
an invariant held at N emit sites; ring roles are thrown away and
reconstructed with a different classifier; the line merger infers
"clip-created endpoint" from position.

Proposed (polygon-engine and encoding hunts converge): the engine emits a
`TilePolygon` with roles in tile-local space at the `localize` handoff. The
tile model is a typed `TileGeom { kind, points: Vec<IPoint>, parts: Vec<Range> }`
with polygon parts tagged outer/hole and clip-created endpoints marked; MVT
delta/zigzag becomes a pure encoder concern; the sort payload is a
format-neutral compact encoding (fixed-width absolute i32 is the same 4 bytes
as zigzag-delta u32; varint delta is an independent optimisation). This
carries the existing ring roles across the tile-local handoff and
consolidates decoding for internal consumers.

Reported by the polygon-engine and encoding hunts.

**Performance account (2026-11-17 performance hunt; encode-write,
emission, line-kernels and sort hunters).** The same mechanism is also the
largest per-tile cost in assemble. The path a line takes is Mercator points
-> clipped points -> tile coordinates -> MVT command words -> sort payload ->
owned command words (`wire_format` allocates a geometry `Vec` and tag `Vec`
per feature and interns attributes into owned tables, two owned strings per
distinct string value, schema key ids turned back into strings) ->
concatenated command words (`merge_same_attr_geometries` sorts features by tag
vector, decodes each stream, builds another vector and clones it into the
survivor) -> absolute segments (`merge_connected_lines` below z14) -> merged
coordinates -> command words -> packed bytes -> feature buffer -> layer
buffer -> tile buffer, three full buffer copies after the varint encode.

Redesign the encode-write hunter calls its highest-conviction rewrite, and
the one that also pays on unique high-zoom tiles where dedup saves nothing:
compile one layer at a time from borrowed records. Validate envelopes and
keep geometry spans, borrowed strings and typed scalars; use `AttrKey` ids
directly with the present-key table filtered from a precomputed alphabetical
schema order; intern ordered attribute tuples into tile-local group ids and
group non-point features by (geometry type, group id) keeping first-member
position and member order (grouping linear rather than a sort by tag
vector); represent merged polygon and z14 line geometry as lists of source
spans; feed sub-z14 line spans straight into the line merger and encode its
output straight to protobuf bytes; precompute message lengths and write
features into their final position in the tile buffer, deleting the packed,
feature and layer staging buffers. Can preserve uncompressed MVT bytes
exactly. What the record side should provide: borrowed geometry and attribute
views, plus first-point, final-cursor and encoded-length summaries so
concatenation rebases only the first pair; coordinate spans for lines bound
for the merger. Different record variants are fine; a universal intermediate
geometry is not needed. The emission and sort hunters add: store attributes
once per distinct visibility interval (fifteen zooms are not fifteen
attribute sets; streets have up to three, at z11 and z14) and reference them
from records, since a bundle of A bytes copied into F records costs F*A;
keep resident commands native and judge spill packing separately, because
compact commands add decode work where today a bulk copy works.

Constraints all four named: preserve point singletons, ocean's exclusion
from same-attribute merge, group placement at first member, singleton ids and
id removal only for groups that merge, the exact segment order into the line
merger, and bitwise float equality including signed zero and NaN. Any
record-format change must replace the payload-byte tie-break in
`sort::key::record_cmp` with an explicit logical order, because changing
serialization otherwise changes feature order; the current comparator orders
feature ids by their little-endian bytes, not numerically, and attributes are
interned in encounter order, so order changes reach attribute tables and
merge destinations, not only compressed bytes.

## STR-014 - Move lines and points onto the integer pipeline

The coordinate-spaces hunt's "bolder version": quantize-early integer
geometry for every kind, so there is exactly one Merc-to-integer conversion,
one per-zoom shift-round and one tile-local conversion. The float Cohen-Sutherland line
clipper, float `to_tile_coords_into`, float DP with Merc tolerances and
`merc_to_tile_px` go away, along with the +-1 shared-vertex disagreement and
the two spellings of "one pixel". A large rewrite of `emit_line_feature` and
the line merger's assumptions, and the only way to make "a shared node lands
on the same tile-local coordinate in every layer" true.

Reported by the coordinate-spaces hunt.

---

# Tests and documentation

## STR-035 - Test layouts mirror history and module privacy, not the design

- `geometry_tests.rs` (loaded via `#[path]`) covers the float side;
  `bounds_boolean_skipped_when_bbox_contained` asserts an ocean property
  (`push_quantized_pieces` in ocean/emit.rs) from inside the polygon engine's
  tests. Proposed: tests per module named by property.
- `shortbread_tests.rs` (`#[path]` from `shortbread/mod.rs`) still mixes ad
  hoc cases, the now-strict spec harness and a dated "2026-03-03 audit" block
  (B1-B7); per-layer tests beside the layer table would read better.
- `LayerBuilder` still carries `test_feature_count`/`test_feature`/
  `test_key`/`test_value` shims, because `wire_format` and MLT tests call
  them; `TEST_CLIP_BOUNDARY` remains because the bounds it exposes are
  private.

Reported by every hunt.

---

# Follow-ups from relation assembly

- `area_sq_meters` uses a midpoint latitude correction. It is not
  translation invariant and can give a thin triangle a large area even
  as its true area tends to zero. Use a translation-invariant edge integral.
- The pre-quantization role inference sample can accept a crossing inner
  when its first off-boundary sample lies inside the shell.
- `.plans/coordinate-integer/` is a stale tree copy that can pollute
  repository-wide searches.
- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
