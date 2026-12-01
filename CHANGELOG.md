# Changelog

## Unreleased

- Dev tools and oracles are brokkr named programs in
  `brokkr.d/programs.toml`: `brokkr run tilegen`, `ocean-build`,
  `archive`, `list` and `clean` replace `brokkr run --with elivagar
  elivagar-devkit -- ...`, with devkit's `--dry-run` now after the name;
  `corpus`, `datasets` and `tools` replace the `elivagar-*` bin
  spellings; and every Node oracle runs as `brokkr run <script-name>`
  under the global lock.
- Devkit selects its host as brokkr does: the `uname` nodename instead of
  `/proc/sys/kernel/hostname`, reserved top-level sections never taken as
  a legacy host table, and a host declared both as `[host.<name>]` and
  `[<name>]` refused instead of the explicit table winning. brokkr's host
  selection and data-path conformance fixtures run against it.

- Tile assembly runs one worker per thread, each reading and encoding
  its own partition or piece tile by tile and handing small chunks of
  finished tiles to the writer; the per-partition encoder threads, the
  rayon encode of whole raw batches and the batch slabs are gone. The
  `--assemble-budget` flag, the devkit and bench `assemble_budget`
  tilegen key and `TilegenConfig::assemble_batch_budget` are removed: an
  old block now fails as an unknown key. `ELIVAGAR_ASSEMBLE_WORKERS`
  defaults to no cap below `--threads` instead of 8, and
  `ELIVAGAR_ASSEMBLE_SPLIT_TARGET` defaults to 16 MiB instead of 64.
  The sidecar counter `max_assemble_batch_bytes` becomes
  `max_assemble_tile_bytes`, `res_assemble_batch_bytes` is gone, and the
  unused assemble wait categories were dropped. Archive bytes are
  unchanged.
- Artifact ocean run copies reach the archive writer as maximal
  contiguous same-payload runs within a zoom, whatever partition, hot
  partition piece or batch edges cut them. Past the dedup cap a cut
  used to store the payload once more, so a split archive could differ
  from the unsplit one; it is now byte-identical, and past-cap archives
  with the ocean artifact can shrink. Below the cap archive bytes are
  unchanged. The oversize top-tile diagnostic now ranks every address of
  a copied run, not only its first.
- Sort chunk files change format: every file, single-partition or
  multi, is sectioned, each section carries a bucket directory, and
  compressed sections are runs of independently framed blocks. Hot
  partition splitting now plans from those directories without reading
  any record, and a compressed piece no longer decompresses its whole
  section prefix. `sort::SortPartition::record_bytes` reports decoded
  record bytes under every codec, so `ELIVAGAR_ASSEMBLE_SPLIT_TARGET`
  means the same under `--compress-sort-chunks` as without it.
  `sort::write_sorted_chunk` and `write_sorted_payload_chunk` write the
  sectioned layout, and a chunk named for one partition must hold
  exactly that partition. A `--skip-to` resume refuses checkpoints and
  chunks from earlier builds. Archive bytes are unchanged.
- New sidecar counters `full_fill_osm_*` and `full_fill_ocean_*` count
  fully covered pyramid subtrees and the full-tile emissions they expand
  into, per producer. Output is unchanged.
- `PmtilesWriter` deduplicates with one XXH3-128 digest per payload
  instead of two SipHash passes, over a flatter index, and gains
  `add_tile_id` for callers that already hold a `TileId`. Duplicates are
  still confirmed byte for byte, so archive bytes are unchanged.
- The experimental MLT encoder writes features straight into mlt-core's
  columnar `LayerWriter`, reusing its buffers across a tile's layers,
  instead of building owned `geo_types` geometry and a `TileLayer` per
  layer. Tests hold the output byte-identical to the old path. The `mlt`
  feature no longer depends on `geo-types` directly.
- A run with the ocean artifact now reads only the artifact directory
  leaves that route ids the extract takes from it, plus the leaves whose
  routing reaches past z14, and retains only the runs meeting those
  ids, instead of loading and sorting the whole world directory before
  assembly. Every directory read is still validated, so the z0-z14
  refusal is unchanged; a defect inside a leaf the run never reads is no longer
  refused by that run (`elivagar verify` checks the whole artifact). The
  `Ocean artifact active` line now counts the retained runs. Archive
  bytes are unchanged.
- `PmtilesWriter::new_streaming` no longer takes a `tmp_dir`: leaf
  directories are now compressed on a background thread while tiles
  arrive, so the raw directory-entry spill file (`dir_entries.bin`, about
  1.4 GB at planet scale) is gone. Archive bytes are unchanged.
- `streets` and `street_polygons` features are now ordered by the
  Shortbread z-order computed from the OSM `layer` tag, `bridge`,
  `tunnel` and road class, elevation first as in the Shortbread authors'
  Tilemaker profile: the clamped `layer` value plus one for a bridge or
  minus one for a tunnel, a bridge winning when both are tagged, then
  road class, then a link below its parent road. A footway bridge now
  paints above the ground motorway it crosses; before, class decided
  first. Features of different z-order rank no longer merge into one
  tile feature, so below z11 a link and its parent road stay separate
  features. `verify` no longer checks street order, since the `layer`
  tag is not an output attribute, and
  `verify::PaintOrderError::UnknownStreetKind` is gone. The sort key's
  rank widens to 16 bits, so `sort::SortKey::new` and `SortKey::rank`
  take and return `u16`, and sort chunk files change format; a
  `--skip-to` resume refuses checkpoints from earlier builds.

- A way whose first and last refs are one node now reads its own
  `area=yes` even when it has too few points to be a ring - a 2 or 3
  point out-and-back, or a ring shortened by missing refs - so it draws
  no line, as in Planetiler. A boundary relation member of that shape
  keeps the relation's line only. A `--skip-to` resume refuses
  checkpoints from earlier builds.

- `water_lines` features are now ordered by their OSM `layer` tag,
  lowest first, as Shortbread 1.0 specifies. A missing or non-integer
  value counts as 0, and values clamp to -128 through 127. Lines on
  different layers no longer merge into one tile feature even where they
  touch and share attributes. The tag is not an output attribute, so
  `verify` cannot check this order. A `--skip-to` resume refuses
  checkpoints from earlier builds.

- The `vector_layers` metadata now advertises `water_polygons_labels`
  from z14 and `water_lines_labels` from z12, the zooms their features
  actually start at, rather than z4 and z9. An archive whose zoom range
  ends below those floors no longer lists the layer. Tiles are unchanged.

- `railway=rail` and `railway=narrow_gauge` zooms in `streets` now follow
  Shortbread 1.0: mainline track, with no or an empty `service` tag,
  appears from z8, and sidings, yards and spurs with a `service` value from
  z10. The two were inverted, as in Planetiler's sample schema.

- Three zooms now follow Shortbread 1.0. `motorway_link` and
  `trunk_link` appear in `streets` with their parent road, from z5 and z6
  rather than z9. `natural=sand` and `natural=beach` appear in `land` from
  z10 rather than z11. A town, village or hamlet tagged `capital=yes` or
  `capital=4` takes kind `capital` or `state_capital` and appears from
  z4, as a city already did; `capital=4` previously left it at its place
  zoom and kind. Water polygon labels stay at z14 throughout: the
  Shortbread text gives that layer no zoom.

- A way is closed when its first and last node are the same node, as in
  Planetiler's OSM reader, rather than when its endpoint coordinates
  coincide. A way whose two distinct end nodes share a location is now an
  open line: no fill, its `area` tag ignored, and both ends kept through
  simplification. The denmark output is unchanged.

- `water_polygons_labels` and `boundary_labels` features are now ordered
  by `way_area`, largest first, and `place_labels` by `population`, as
  Shortbread 1.0 specifies. Equal values keep the previous order. Only
  feature order within those layers changes. `verify` now checks the
  order and reports a feature missing its sort attribute, so it rejects
  archives built before this change.

- `water_polygons` and `water_polygons_labels` now carry `way_area`, as
  Shortbread 1.0 lists, in square metres. It is the true area of the
  source polygon, the measure `boundary_labels` already uses, rather than
  the projected area the schema text names. Water polygons with different
  areas no longer merge into one tile feature, which grows a denmark
  archive by about 1.7%. Archive metadata declares the new field, so
  `verify` rejects archives built before this change.

- A closed way's own `area` tag now picks its reading, as Planetiler's
  OSM reader does: `area=yes` keeps only the area layers (no street,
  pier, dam or other line for a pedestrian plaza or a pier outline) and
  `area=no` keeps only the lines. A closed way without the tag is still
  both. A boundary relation member tagged `area=yes` keeps the
  relation's line but draws none from its own admin tags. Relations are
  unaffected. Resume checkpoints move to v17.

- The rect-clip snap certificate no longer refuses a hole cut by the same
  line as its outer, which sent most such cuts to the exact boolean: a
  computed-ocean denmark run drops from 20.3 s to 15.7 s and the
  artifact-active one from 8.5 s to 8.0 s. Ocean policy is v14; older
  ocean artifacts must be rebuilt.

- New sidecar counters `rect_clip_osm_*` and `rect_clip_ocean_*` count
  every polygon tile cut by route: skipped, copied whole, clipped by the
  fast path, or sent to the exact boolean, with the reason. `ocean-build`
  now reports its ring-cap, ocean and other end-of-run counters to the
  sidecar like a run does. Output is unchanged.

- `--fanout-cap` now counts each polygon feature once: the tile count is
  the union over every world copy of a way and every world copy of every
  component of a multipolygon relation. A seam-crossing polygon or a
  relation of many components could previously pass a cap that the
  feature as a whole exceeds. The first zoom over the cap still ends the
  feature at every deeper zoom, and `fanout_capped_*` counters count one
  event per feature and zoom. Runs without caps are unaffected. Resume
  checkpoints move to v16, so a checkpoint written before this change is
  refused.

- Ways crossing the antimeridian emit every world copy that reaches the
  world, not only the copies one world either way, so a way lifted further
  out keeps that content. A line ending near the antimeridian now also
  appears in the buffer of the edge tile across it. A way polygon copy
  that only touches the world edge is no longer clamped into the edge
  tile.

- A polygon whose tile cut splits it into several pieces while it still
  has holes is now clipped by the exact boolean, which decides which piece
  owns each hole. The fast clipper used to attach a hole to the first
  piece containing its first vertex, and rounding can make two pieces
  overlap there.

- The fast tile-cut clipper now checks every cut that rounds a crossing.
  Rounding moves an edge, and when the moved edge could reach a hole, a
  sibling piece, another rounded edge or its own polygon, the polygon is
  clipped by the exact boolean. Before, a hole could poke a sliver out of
  its shell, a cut piece could cross itself, and two pieces of one cut
  could overlap. Ocean policy is v13; older ocean artifacts must be
  rebuilt.

- A closed way that winds the world no longer emits a fill, an interior
  label or a `way_area` measured from the chord its lift closed it with;
  those matches are refused and counted as
  `osm_way_winding_interior_matches_refused`. Its lines draw the real
  closing edge instead of retracing the way back across the world.

- Boundary label `way_area` and its area-based minimum zoom integrate each
  ring edge exactly instead of with a midpoint rule. A ring lifted across
  the antimeridian measures the same as its unlifted copy, and thin rings
  with long near-vertical edges no longer report inflated areas. Seven
  Denmark boundary labels change `way_area`; no label changes zoom.

- Sidecar marker and counter stamps are boot-clock microseconds since
  process start, as brokkr's sidecar contract requires, instead of
  monotonic time since the first FIFO open. Each line goes out in one
  write of at most 512 bytes to a descriptor that must be a FIFO, and
  undelivered lines are reported as the `sidecar_fifo_dropped_lines`
  counter at the end of a successful run. The channel is Linux-only.

- Tile generation carries typed geometry through sorting and assembly.
  The Denmark benchmark used less assembly time and allocated less memory.
  Equal-key features with the same ID can change order within a tile.
  The ocean artifact now requires policy v11. Rebuild it with
  `elivagar ocean-build` before generating tiles with the artifact.

- Below z14, line merging produces the same paths for any ordering of
  the input segments. A segment supplied in both directions is kept in
  the lexicographically smaller direction before joining.

- OSM lines and points now share the polygon base grid. Lines simplify and
  clip in integer coordinates, and way polygons use the base grid for their
  first visible zoom.

- Multipolygon relations assemble by endpoint node identity with exact E7
  salvage, and fill connected inner networks and ambiguous outer junction
  blocks by integer parity. Outer rings mapped as separate closed ways
  fill where they overlap, even when they share nodes.
  World-winding relations and lift groups spanning a world are refused.
  The `multipolygon_` counters now include `duplicate_members`,
  `winding_relations`, and `unrepresentable_relations`.
  `unclosed_chains` now counts unrecovered member edges. A member listed
  twice counts once, so a doubled hole is a hole rather than fill.

- Lines near a tile edge now also appear in the neighbouring tile's
  buffer, as polygons already did, so strokes join cleanly across tile
  seams. Tiles carry slightly more line geometry; points are unchanged.

- Ocean policy version 9 covered the polygon snapping change below, which altered ocean
  tiles without a version bump, so v8 artifacts built before and after it
  could not be told apart. Version 10 covered the polygon fixes that keep
  tiny contours and clip world-edge geometry to its tile buffer.

- `--compression-level` above 9 with gzip is now a configuration error
  instead of a panic, and brotli encoder failures are reported instead
  of dropped. A PBF that repeats a way id is rejected with the id named,
  rather than building relation geometry from whichever copy came first.
  Corrupt sort chunks whose records are out of order, and payloads too
  large for the chunk format, now fail the run.

- Brotli `--compression-level 11` is accepted by the CLI and by tilegen
  blocks. The ocean shapefile reader refuses a hole ring that lies
  outside its outer. The `--sort-budget` documentation states the real
  peak sort memory as a multiple of the flag.

- The input PBF is opened once and every reader in a run is checked
  against that same file, so replacing the file mid-run can no longer
  mix two versions of it. A PBF block with an out-of-range tag or
  relation role index now fails the run naming the element, instead of
  building from a silently truncated tag list.

- Polygon intersection snapping follows i_overlay 9.2.0: a rounded
  crossing that lies close to its exact position is kept instead of being
  snapped to a nearby segment end, and crossings on axis-aligned segments
  round instead of truncating. Polygon output changes slightly, mostly by
  one unit at vertices where outlines cross.

- Planet builds are about 20% faster on a 24-thread, 28 GB host (11:42 to
  9:18 measured). The relation tail no longer re-reads the whole input
  when relations outgrow their buffer, it reads back only the relation
  blocks; the way index is loaded sequentially before the tail instead
  of faulting in page by page; PMTiles leaf directories are compressed in
  parallel; and assemble reads sort records into reusable buffers instead
  of one allocation per record, which also cuts its page faults. Output
  is unchanged.

- The binary moved to its own crate: install it with
  `cargo install elivagar-cli`, which still installs a binary named
  `elivagar`. The `elivagar` crate is now the library alone. The
  `reference/` documents no longer ship inside the crate; read them in the
  repository or on the docs site.

- SIGTERM and SIGINT now stop `elivagar` with exit status 128 plus the
  signal number and a one-line note that the output is incomplete, instead
  of the process dying by the signal. A profiled build writes its hotpath
  report first, covering the run up to the signal.

- Archive provenance records `build.elivagar.source_xxh3_128`, a content
  digest of the compiled source, so two builds of one dirty commit can be
  told apart. Readers that ignore unknown `build` members, as 0.2.0 does,
  are unaffected.

- Internally, polygon geometry, clip rectangles and pins carry their base
  grid types, and per-cell zoom coordinates stay inside cell emission.

## 0.2.0 - 2026-11-15

- Archives built from a published crate now stamp the commit recorded in
  the package's `.cargo_vcs_info.json`. Previously the build asked git,
  which inside a registry cache could answer with an enclosing
  repository's commit.

- Closed lines simplify the same way whichever vertex their source way
  starts at, on input with injected shared-node pins; the source start is
  no longer kept for its own sake. Raw input still keeps it, since its
  block-local pins cannot see junctions across blocks. On raw input,
  two-node ways now count toward shared-node detection, so a short
  connector pins the vertex it joins.

- A malformed ocean shapefile (a bad index entry, or a selected record
  with bad framing, shape type, bounds or geometry) now exits 65 as
  refused input, in both `run` and `ocean-build`, instead of exit 2.
  `PipelineError::kind()` reports `InputRefused` for it. Shapefile reads
  that fail to deliver their bytes keep the I/O rule: 74 with an OS
  errno, 2 without. Error text is unchanged.

- A PBF block that pbfhogg labels mixed (for example one carrying a
  changeset group beside its ways) used to be dropped whole, silently; its
  nodes, ways or relations are now read. A block holding more than one
  element kind, including a relation hidden in a way group, now refuses
  the input (exit 65) instead of losing the elements its label did not
  name. In locations-on-ways input, ways with node refs but no inline
  coordinates are now counted in the missing node ref statistics.
  Single-kind blocks, as pbfhogg's writer produces, give identical
  archives.

- A line or point copy lying wholly outside the world, such as the far
  copy of a way unwrapped across the antimeridian more than once, is no
  longer clamped onto the edge tile and encoded far outside it (up to
  saturated i32 coordinates); it covers no tile. Lines reaching past the
  world edge take the clipped path instead of the unclipped single-tile
  one. An ocean shapefile record with a point outside its declared bounds
  now fails as invalid input when the record is selected. Lines and points
  that do not cross the antimeridian produce unchanged tiles.

- A closed line that simplifies onto its farthest-pair chord is kept as a
  closed out-and-back along that chord instead of being dropped. Whether
  such a loop vanished used to depend on which vertex its source way
  started at: started at an extremity it was dropped, started anywhere
  else it shipped as the same out-and-back once rounded to tile
  coordinates. Output changes at z7-z13 in boundaries, streets and pier
  lines, all added geometry; the boundary-line oracle's advisory
  palindrome count rises accordingly, its duplicate gate stays at 0.

- Lines without pinned vertices are simplified at every zoom again. The
  zoom-to-zoom cascade they used ran Douglas-Peucker only at z13: its
  convergence skip took the largest deviation among removed points as proof
  that nothing more could go, so z12 and below carried z13 detail. Every
  line now simplifies its source directly at each zoom's tolerance, the rule
  lines with pinned vertices already followed. Output changes at z0-z12 in
  the line layers (boundaries, ferries, water lines, pier lines and the
  rest); z13 and z14 are unchanged.

- Phase12 no longer aborts on four input or disk conditions. A node block
  after the first way block on the node-store path, and a node ID at or
  above 2^40 in the compact sorted store, now refuse the input (exit 65);
  the sorted store used to size its directory by the largest ID. Sort
  chunk and way index write failures now exit 74, or 2 when the OS
  reported no error. Library breaks: `NodeStoreError` gains `IdCap`,
  `SpillCoalescer::finish` returns `io::Result`, and
  `WayIndexWriter::put` returns `io::Result`. Valid inputs produce
  identical archives.

- An OSM polygon whose antimeridian-unwrapped coordinates lie too many
  world widths out for the integer polygon engine is now skipped and
  counted (`osm_polygon_copy_unrepresentable`) instead of aborting the run
  or overflowing the engine's arithmetic. An ocean shapefile with a finite
  point or record bounds outside the projected world (normalized
  `[-1, 2]`) now fails as invalid input. Valid inputs produce identical
  archives.

- Breaking: `archive::VectorLayer` gains a required `fields` map.
  `shortbread::Layer::fields()` supplies the canonical TileJSON declarations.
  Generated archive metadata now includes complete per-layer field maps.
  Verify rejects metadata field maps that differ from the profile, undeclared
  MVT attributes, and values with the wrong schema type, including integer
  versus floating-point mismatches.


- Breaking: `shortbread::LayerMatch`, `Attr`, `AttrValue`, `match_element`,
  `Tags`, `GeomExpect`, `OsmGeomType` and `Layer::accepts` are
  crate-private; they had no consumer. `Layer` and the kind enums keep
  their API. Attribute keys are one typed schema: a value of the wrong type
  for its key, or a `kind` not built from a kind family, no longer compiles,
  and a sort record whose value type disagrees with its key's fails the run
  (exit 2). The experimental MLT encoder types each property column from the
  schema and fails a tile carrying an unknown key or wrong-typed value
  instead of widening that column to strings. Archives elivagar writes are
  byte-unchanged.

- Breaking: the archive writer no longer knows the Shortbread schema. A
  producer describes its tileset with `PmtilesWriter::set_tileset` and the
  new `archive::Tileset` / `archive::VectorLayer`; a writer given none
  writes no `name` or `type` and an empty `vector_layers`, where it used to
  declare all 26 Shortbread layers. `set_ocean_only_metadata` is removed.
  The public `provenance::build` (no caller) is removed and
  `provenance::producer_config_diff` is crate-private. Archives elivagar
  writes are byte-unchanged.

- Breaking: `NodeStore` and `SortedNodeStore` puts return
  `Result<(), node_index::NodeStoreError>`. Negative node IDs, IDs that are
  not strictly increasing under `--force-sorted`, IDs over the flat index
  safety cap and unaddressable IDs now fail the run with exit 65 instead of
  aborting the process; flat index growth and remap failures exit 74 with
  their OS error. A polygon over the 500-ring cap in a clip rect too small to
  split, proven impossible, exits 70 rather than aborting. A sort record that
  does not decode during assembly, including trailing bytes, a bool byte
  other than 0 or 1 and non-UTF-8 strings, now fails the run (exit 2) where
  it used to drop the feature or its attributes silently. Multipolygon
  salvage is counted in new `multipolygon_*` sidecar counters.

- Breaking: verification reports expose typed `TileFinding`, `Finding` and
  `PaintOrderError`, with `tile_error_count` counting beyond the first 100
  retained diagnostics. Verification completes traversal past that cap.
  Operational tile reads now abort with exit 74, opaque failures with 2;
  rejected payload bytes remain findings (exit 1). Container and metadata
  errors carry `DecodeError` and exit 65, preserving their original causes.

- Breaking: archive reads, header decoding and `tile_detail` return typed
  `DecodeError` with a kind, locus and preserved cause. Inspect, SVG and diag
  return `PipelineError`: rejected bytes exit 65, OS I/O exits 74, and invalid
  diag coordinates exit 64. Inspect prints unreadable metadata diagnostics
  before returning the failure. Diag continues after feature decode failures.
  `VerifyError::Decode` retains archive causes.

- Sort chunk reads and writer `resume`/`finish` return typed `sort::ChunkStoreError`.
  Retained chunk rejections, including deferred assembly reads, now exit 3
  with `ResumeRefusal::ChunkStore { kind }`; fresh read-back failures remain
  exit 2 and OS I/O failures retain exit 74. Writer resume validates retained
  headers before deleting leftover chunks.

- Ocean artifact admission and reads now expose `ArtifactRefusal` through
  `PipelineError::artifact_refusal()`, with `KeyMismatch` naming differing
  identity fields. Refusals exit 4 while OS failures retain exit 74 and their
  causes. Shapefile point and part reads preserve the original I/O error.


- Breaking: `PipelineError` is no longer a public `String` tuple. It is an
  opaque error with `kind() -> ErrorKind` (config, refused input, refused
  resume, refused ocean artifact, OS I/O, internal, unclassified),
  `resume_refusal() -> Option<&ResumeRefusal>` naming why a `--skip-to`
  resume was refused, `message()`, and the underlying cause as `source()`.
  `From<String>` is gone. A class is claimed only with evidence: an I/O
  error without an OS errno is unclassified, never a guessed refusal.
- Breaking: the binary's exit codes follow one table, documented in the CLI
  reference: 2 unclassified, 3 refused resume, 4 refused ocean artifact,
  64 invalid invocation (clap usage errors included, previously 2; library
  validation errors, previously 1 or 2), 65 refused input, 70 internal,
  74 OS I/O, with `verify` keeping 1 for a failing report. Pipeline and
  subcommand failures previously all exited 1. `elivagar --version` now exists. A checkpoint that
  cannot be read for a reason other than absence is reported as the read
  failure rather than as a missing checkpoint. Tile output is unchanged.

- Breaking: `TilegenConfig` now takes `ocean: Option<OceanInputs>`, checked
  `SimplifyFactor`, and checked `FanoutCaps` instead of separate optional
  ocean paths, a raw f64 and a raw cap array. Ocean spec and fanout parsers
  are available to library callers. Non-finite simplify factors are rejected;
  MLT without build support is refused before phase work. Valid requests
  retain their output and provenance bytes.

- Breaking: `TilegenConfig` loses `ocean_artifact_key` and
  `ocean_only_metadata`. They existed only so `ocean_build` could fake a
  tilegen run; the artifact is now its own assembly role, which derives its
  whole tile contract from the artifact key and refuses a key naming a
  compression level or zoom range the artifact does not have. A run can no
  longer be configured as builder and consumer at once. Artifact and tile
  output are unchanged.

- The `build.dirty` provenance flag no longer reads a tree whose only
  change is `.brokkr/results.db` as dirty when that path sorts first, reads
  quoted markdown names as markdown, judges new untracked directories file
  by file, and counts a source file renamed to markdown as dirty. Under
  brokkr the build script now reruns, and the crate rebuilds, only when
  HEAD or the git status changes, instead of on every cargo call. Tile
  output is unchanged.

- Breaking: removed the unused crate-root exports `RingOrientation`,
  `ring_is_simple` and `ring_role`. These polygon helpers are now
  crate-internal. Tile output is unchanged.

- `verify` holds its tile-level error list to the documented 100: a tile
  carrying several structure findings could push the report past the cap.
  Pass and fail verdicts and tile counts are unchanged.

- `PmtilesWriter::write_to` consumes the writer, and both writer modes now
  publish by renaming a fresh, exclusively created sibling over the output
  path after closing it. The in-memory mode used to truncate an existing
  file in place, and the streaming partial had the fixed name
  `<output>.partial`, which a stale or linked file could alias; the
  partial is now `<output>.partial-<pid>-<n>` and is removed if the
  writer is dropped unpublished. No archive write can rewrite an existing
  inode, so a run mapping the ocean artifact survives its replacement.
  Output unchanged.

- Every Shortbread `kind` value is declared in a typed family (water,
  pier, dam, aerialway, ferry, public transport, place, site, street label
  point and bridge kinds join `LandKind`, `StreetClass` and `LinkClass`),
  and each declaration asserts at compile time that its names are distinct
  and present in the wire interning dictionary, so a new kind can no
  longer silently miss it. `StreetKind::label_name` is removed. Output
  unchanged.

- A polygon feature whose only ring has zero area is kept as a one-ring
  outer by `tile_detail` and by MLT conversion, as MapLibre's
  `classifyRings` keeps it, instead of decoding to no components and
  failing MLT encoding. Zero-area rings among two or more are still
  skipped. Output unchanged.

- One MVT protobuf message reader. `tile_detail`, `verify`, `svg`, `diag`
  and the ocean artifact splice walk tile, layer, feature and value
  messages through `mvt::message`, so a truncated tag or field now fails
  everywhere instead of silently ending a walk. `verify` checks payload
  structure strictly: unknown and duplicate singular fields, features
  without geometry, undecodable values (referenced or not) and tag indices
  outside the layer tables fail the tile, and it parses each tile once
  instead of four times. `tile_detail` strict mode also rejects duplicate
  layer name, extent and version fields; a packed tags or geometry field
  ending inside a varint is refused in both modes instead of being
  repaired by the next occurrence; and polygon ring area wraps to the
  first vertex, as MapLibre's does, which changes tolerant output only for
  unclosed rings. Ring grouping is one rule shared by `tile_detail` and
  MLT. The artifact splice admits only a payload holding exactly one
  ocean layer and nothing else, and takes it verbatim. Output unchanged.

- A resume now refuses a multi-partition sort chunk whose section table
  is corrupt (out-of-order partitions or offsets, a zero-record section,
  a table or section running past the file) instead of deriving silent
  zero-size sections from it. A missing chunk on `--skip-to ocean` is
  reported by id and directory rather than a guessed filename.

- The provenance `build` block is typed. `build.rs` writes it once as
  generated Rust instead of string env vars that provenance parsed back,
  and a failed `git status` at build time now records `dirty` as null
  instead of false. Wire shape and bytes are otherwise unchanged.

- Sort keys are a type. Breaking: `sort::SortKey` is a packed `u64`
  newtype rather than an alias, minted by `SortKey::new(TileId, Layer,
  rank)`; `make_sort_key`, `tile_id_from_key`, `layer_from_key`,
  `priority_from_key` and `partition_from_key` become the methods
  `tile`, `layer` (an `Option<Layer>`, with `layer_byte` for the raw
  byte), `rank` and `partition`, and `from_raw`/`raw` cross the chunk
  wire. `sort::PayloadRecord` is replaced by the named
  `sort::PayloadRef { key, offset, len }`. `partition_start_tile_id`
  returns a `TileId`, and `archive::TileRuns::covering` takes one. A
  sort record whose layer byte names no layer is now refused when
  assembly reads it back, instead of by the encoder. Chunk bytes and
  output are unchanged.

- One PMTiles archive module. Breaking: `pmtiles_reader` and
  `pmtiles_writer` are replaced by `archive`. `PmtilesReader` and
  `ArchiveView` merge into `archive::Archive`, which reads through
  positional reads (the memory map is now crate-internal, used only for
  the ocean artifact). The header is the typed, losslessly decoded
  `archive::Header` with `TileType`, `Compression` and `Clustering`
  enums and named E7 bounds and center, replacing the raw byte array and
  its per-field accessors; `TileDecoder::from_header_fields` becomes
  `for_contract` over those enums. `read_all_runs` returns `TileRuns` of
  `TileRun` (non-zero run length, `TileId` start, `BlobRef` payload);
  `RawDirEntry`, `TileEntry`, `find_entry`, `read_directory`,
  `read_tile_raw`, `decode_directory`, `decode_mvt_layers`, the gzip and
  byte helpers and `HEADER_SIZE` leave the public surface, and
  `read_tile` and `raw_blob` take a `BlobRef`. The reader now refuses
  leaf pointers outside the leaf section, payloads outside the tile data
  section, leaves whose first id differs from their pointer, and runs
  crossing their directory routing interval; nested leaves are followed
  to four directory levels instead of being dropped. `PmtilesConfig` is
  built by `PmtilesConfig::new` from `LonLatBbox` and `MapCenter`, which
  refuses non-finite, out-of-range or inverted geography before any tile
  work. `inspect` and the readability errors print unrecognized header
  bytes by value. `svg` and `diag` refuse archives that are not MVT +
  gzip instead of decoding their payloads as MVT. Output is unchanged.

- One MVT geometry command decoder. `tile_detail`, `verify`, `svg`,
  `diag`, the line merger and the MLT encoder all decode through
  `mvt::decode`, which owns command ids, truncation, zigzag, the
  ClosePath cursor rule and the strict spec 4.3.4 grammar. `tile_detail`
  returns identical detail for every input it accepted before, in both
  modes; some strict-mode error messages changed wording. `verify` reads
  geometry and tag varints with the protobuf reader, rejecting overlong
  varints its hand parser let through. `svg` fails a tile with a wire
  error instead of drawing what decoded before it. `diag` is now the
  public `diag` module and prints a per-feature decode error instead of
  partial rings. Output is unchanged.

- Resume records are split by producer (checkpoint v11). `checkpoint.txt`
  holds only what the PBF phase depends on and derives; the ocean chunks'
  identity moved to a new completion record, `chunks_complete.json`,
  which replaces `sort_chunks.count` and is written after the ocean
  phase. `--skip-to ocean` now admits a different ocean input, or none,
  since it rebuilds the ocean; `--skip-to sort` and `assemble` refuse an
  ocean identity that differs from the run's. The artifact's compression
  level no longer gates a resume, as chunks hold geometry. A full run
  fails if it cannot clear the tmp dir. Ocean, input and producer-config
  refusals now emit `resume_refusal_*` counters. Earlier checkpoints are
  refused. `sort::ChunkCompression` gains serde derives. Output is
  unchanged.

- `TilegenConfig` budgets are typed instead of zero-means-default.
  Breaking: `sort_chunk_size`, `way_inflight_budget` and
  `assemble_batch_budget` are `Option<resources::ByteBudget>`,
  `dedup_cap` is `Option<NonZeroUsize>`, `fanout_caps` holds
  `Option<NonZeroU32>` per layer with `None` uncapped, `threads` is a
  `NonZeroUsize` and `ocean_build` takes one. The new public `resources`
  module owns the defaults, the minimums (now enforced for library
  callers too) and `default_threads()`. Every budget, worker count and
  env knob is resolved once per run and emitted as `res_*` sidecar
  counters; a malformed env knob now fails the run even when its phase
  is skipped. `-j 0` is rejected. Output is unchanged.

- New public `tiling` module: the profile top zoom `MAX_ZOOM`, the
  archive ceiling z31, and a validated `TileId` owning the only Hilbert
  conversions and per-zoom id ranges. Breaking: the writer's
  `xy_to_tile_id`, `try_xy_to_tile_id` and `tile_id_to_zxy` and sort's
  `zoom_from_tile_id` are removed in favour of `TileId::at`,
  `TileId::from_coord`, `TileId::coord` and `TileId::zoom`;
  `PmtilesWriter::add_run`, `sort::make_sort_key` and
  `sort::tile_id_from_key` take or return a `TileId`. Output of a full
  z0-z14 run is unchanged.
- Out-of-range tile ids are refused instead of misread: the directory
  reader and `add_run` reject ids and runs past the last z31 tile, sort
  keys refuse tiles beyond z14 instead of clamping them into the last
  partition, and `verify` counts addressed tiles at every archive zoom.
- A narrowed `TilegenConfig` zoom window now truncates rather than
  re-plans: lines and polygons are built over each layer's own zoom
  range and only emission is cut, so a narrowed archive's OSM tiles
  equal a full build's at those zooms, and the metadata advertises only
  the layers the window can hold, clamped to it.
- pbfhogg 0.6 as the PBF reader, plus hotpath 0.31 and the pmtiles 0.28
  dev-dependency. Output is unchanged.
- Computed ocean follows the same truncation rule: one ocean plan owns
  the two passes (z0-z7 on a z7 grid, z8-z14 on a z14 grid), and a
  narrowed window only cuts their emission, so its ocean tiles equal a
  full build's. A single `z0-z14` shapefile against the world artifact
  now judges band ownership on both pass grids; before, its low pass was
  pruned on the z14 grid.
- The world ocean artifact is admitted once at run entry, so a key
  mismatch fails before phase12 instead of after it; its directory is
  still read only at assembly.
- An artifact-owned tile whose OSM features all encode to nothing keeps
  its artifact ocean; it used to be dropped. Denmark output is unchanged.
- A `TilegenConfig` naming a simplified ocean shapefile or an artifact
  without the full shapefile is an error instead of silently no ocean.
- Checkpoint format v10. It adds no field; v9 checkpoints are refused
  because chunks built on the old pass grids carry identical keys.
  Artifact bytes and `OCEAN_POLICY_VERSION` are unchanged.

Design-hunt fixes, tenth wave. This changes output.

- A multipolygon relation gets one label point per zoom instead of one
  per outer ring, matching the Shortbread spec and Planetiler, in
  `boundary_labels`, `water_polygons_labels`, `addresses`,
  `streets_polygons_labels`, `public_transport` and `pois`. Denmark's
  boundary labels drop from one per island to one per relation.
- The line merger and its invariant checker moved into geometry, and
  assemble's piece planner sits beside the claim window it feeds.
- Way ids and coordinates are typed through the way index.
- Rendered-pixel tolerances and area thresholds derive from one
  `RENDER_PX`, with every value and comparison unchanged.

Design-hunt fixes, ninth wave. The ocean artifact key moves to
`OCEAN_POLICY_VERSION` v8, so the world ocean artifact must be rebuilt
with `ocean-build`; ocean geometry is unchanged.

- Ocean full-tile fills carry one reserved feature id instead of 0,
  which the first fragment of an overlapping source piece also used;
  identical fills still deduplicate across pieces.
- `--dedup-cap 0` is refused instead of silently meaning the default;
  the default cap is a named public constant.
- The node store is one `NodeStore` type over its two backends, with
  typed node ids and coordinates; the old names remain as aliases.
- Dead code removed: the parked multi-zoom float simplifier, the float
  Sutherland-Hodgman polygon clip, unused geometry and debug helpers,
  and MVT value variants the pipeline never produces.
- New tests: a seeded polygon property suite, sort chunk record round
  trips through every codec, and ocean band ownership checked against
  assembly's actual copy ranges.

Design-hunt fixes, eighth wave. This changes output.

- Feature ids in layers fed by more than one OSM element type
  (addresses, POIs, public transport, land and others) are encoded as
  `osm_id * 10 + type` (node 1, way 2, relation 3), the Planetiler
  convention, so a node, a way and a relation with the same number no
  longer share an id. Ids stay within JavaScript's exact integer range;
  single-source layers keep raw ids.
- Centroid label points (`water_polygons_labels`, convex addresses) use
  the area centroid with holes subtracted instead of a vertex average.
- Archive metadata is built as one typed document; duplicate top-level
  keys are an error.
- Checkpoint v9: ocean mode and effective-path facts are typed enums
  shared by checkpoint and provenance; provenance bytes are unchanged.

Design-hunt fixes, seventh wave. This changes output.

- In locations-on-ways mode the data extent now covers the inline
  coordinates of every way, not just the nodes the PBF still carries
  (pbfhogg drops untagged nodes by default). Denmark's extent grows,
  so its ocean band and tile coverage grow with it; checkpoint v8.
- PMTiles headers carry the extract's real bounds and center instead
  of the whole world; the ocean artifact keeps world bounds.
- Address points use the polygon centroid only for convex polygons
  without holes and point-on-surface otherwise, as the Shortbread spec
  declares.
- `--locations-on-ways` asserts the PBF header feature instead of
  overriding it, so a PBF without inline locations is refused rather
  than producing an archive with every way dropped.
- A run that cannot identify its input PBF refuses instead of writing
  an archive with no provenance block.
- An unknown layer id in a sort record is a typed error instead of a
  silent drop; the sort record's command count is checked.
- Pinned vertex masks are checked against their rings, so a desync
  fails loudly instead of being padded.

- MLT archives record tile compression `none` in their provenance
  contract and sidecar counters, matching their header, instead of the
  gzip default they never used; `--tile-format mlt` with
  `--tile-compression brotli` is refused by the library, not only by the
  CLI help. MVT contracts are byte-identical.
- The per-zoom compression policy and the version label provenance
  records for it are defined side by side.
- Library callers passing a compression level the assembler cannot use
  are refused before any IO, in both `run` and `ocean_build`.

Design-hunt fixes, fourth wave. Output-neutral: a fresh denmark build is
byte-identical to the third wave's.

- Env knobs (`ELIVAGAR_ASSEMBLE_WORKERS`, `ELIVAGAR_ASSEMBLE_PARK_BUDGET`,
  `ELIVAGAR_ASSEMBLE_SPLIT_TARGET`, `ELIVAGAR_REL_BLOCKS_CAP`) fail the
  run on a malformed value instead of silently using the default, so a
  results row can no longer claim an arm the run never took.
- A computed-ocean run checks the shapefiles it reads against the key it
  recorded, so a shapefile replaced mid-run is an error rather than a
  silent mismatch between chunks and provenance.
- Retained ocean artifacts carry a key-hash prefix in their name, and
  retention no longer deletes an older copy before its replacement link
  exists. The artifact zoom contract no longer admits a z15 tile.
- Artifact run copies walk per-zoom id ranges rather than every tile id.
- Boundary admin levels have one typed parser; comma-formatted way
  levels such as `0,2` are rejected.
- `inspect` reports whether an archive can be validated.
- A golden test pins a small ocean's decoded tile digest together with
  `OCEAN_POLICY_VERSION`, so an ocean change without a policy bump
  fails the build.

Design-hunt fixes, third wave. This changes output: the ocean artifact
key moves to `OCEAN_POLICY_VERSION` v7, so the world ocean artifact must
be rebuilt with `ocean-build`.

- The polygon rect clipper rounds a clip crossing from a canonical
  endpoint, so two rings sharing an edge in opposite directions cut it
  at the same point; opposite traversals used to land one unit apart and
  leave a sliver of missing fill.
- Sites emits `kind=sports_center` as the Shortbread spec expects, while
  still matching the real OSM tag `leisure=sports_centre`. Street polygon
  labels classify by `aeroway`, and `rail` and `narrow_gauge` take their
  z8 or z10 zoom from `service` as specified.
- Computed-ocean archives record the shapefile source key in their
  contract, so archives built from different water-polygon releases are
  no longer contract-identical. Artifact keys travel as typed values and
  can no longer be dropped from provenance by a JSON round-trip.
- Resume refuses obsolete sort-chunk filenames and a different partition
  split zoom instead of falling back to a legacy merge, and the legacy
  single-reader assemble path is gone.
- Library callers running more than one tilegen in a process get
  markers in the right FIFO and counters reset per run.
- OSM length and number parsing has one implementation; building
  heights accept feet-and-inches values such as `5'6"`.

Design-hunt fixes, second wave. Changes OSM output; ocean is unchanged.

- Shortbread matchers no longer give up when one key carries an unlisted
  value: `amenity=shelter` with `highway=bus_stop`, a railway station
  with any amenity, and similar multi-key objects now match, in
  `public_transport`, `streets`, `street_labels` and the street polygon
  layers.
- Relation rings no longer lose their last vertex during antimeridian
  unwrapping, members are unwrapped before assembly, and triangular
  relation outers are kept.
- `--fanout-cap` counts tiles with the tile buffer, so it no longer
  undercounts, and is accepted only for the OSM polygon layers it can
  affect.
- Unsorted PBF input requires `--allow-unsafe-flat-index` (or
  `--force-sorted`) instead of panicking mid-run on modern node ids.
- Resume refuses a changed `--compress-sort-chunks` (checkpoint v7) and
  a missing or invalid chunk-count record, which previously let a
  crashed ocean phase resume as complete. Compressed chunk writers no
  longer stage a whole chunk in memory.
- MLT archives get the same tile post-processing as MVT, including line
  merging. MVT attribute interning is `u32`, so tiles with more than
  65,535 distinct keys or values no longer alias attributes.
- `verify` caches each payload's whole outcome and checks paint order
  through the profile's own rank recovery. Statistics reset per run
  for library callers that run more than once in a process.
- The PMTiles directory has one codec shared by reader and writer, with
  a round-trip property test.
- New `reference/coordinates.md` describes the coordinate spaces and
  conversions.

Correctness fixes from the 2026-10-28 design hunt, first wave. This
changes output: the ocean artifact key moves to `OCEAN_POLICY_VERSION`
v6, so the world ocean artifact must be rebuilt with `ocean-build`.

- The polygon engine no longer promotes a hole into the outer slot when
  the outer collapses under rescale, simplification or cleanup; the
  shape is dropped instead of emitting a filled hole.
- Multipolygon assembly pairs each inner ring with the smallest outer
  that contains it, tests containment on a vertex off the outer's
  boundary, and classifies role-less rings by containment depth rather
  than winding. Inner rings touching their outer at a shared node no
  longer fill the hole.
- Street labels take kind and zoom from one key order, so a way tagged
  with both aeroway and railway gets the aeroway zoom.
- Relation member ways crossing the antimeridian decode correctly; the
  way index delta decoder saturated instead of wrapping.
- Sort records cap attributes at the count they declare and truncate
  long strings on a UTF-8 boundary instead of emptying them.
- The PMTiles writer refuses out-of-order or duplicate tile ids instead
  of silently corrupting the directory.
- The PMTiles reader decompresses tiles by the header's compression,
  reads metadata as strict UTF-8, and bounds every read by the file.
- Malformed ocean shapefile records are an error rather than skipped;
  `ocean-build` keys the artifact on the bytes it actually read.
- `verify` enforces the MVT command grammar and checks ocean rings with
  an overflow-safe decoder. The corpus gate's Strict decoder rejects
  malformed command streams, duplicate fields and missing geometry.
- `inspect` shows the real section layout, parses metadata as JSON, and
  reports the contract exactly as the corpus gate reads it; a provenance
  block without a build member is a complete contract.
- `svg` and `diag` refuse out-of-range tile coordinates; `svg` colours
  and orders layers by identity and rejects unknown `-l` names.
  Oversized byte-size arguments are refused instead of wrapping.
- The line merger no longer joins lines through a point on the buffered
  tile boundary. Two lines leaving a tile through the same quantized
  point were spliced into an out-and-back spike (three on norway's admin
  boundaries, the largest nearly a quarter of a tile). Affected lines are
  now split there instead; no line coverage changes. A witness-based
  invariant checker verifies every merge in debug builds.
- The boundary-line oracle gates on duplicate sub-lines only; palindrome
  and spur counts are advisory, with a retrace-extent census. They cannot
  tell degenerate real geometry from a fabricated spike.
- Bumped protohoggr 0.4 to 0.5, hotpath 0.27 to 0.29, mlt-core 0.16 to
  0.22 and pmtiles 0.24 to 0.25 (dev). The MLT encoder now asks for
  mlt-core's default consumer profile explicitly, since 0.21 replaced
  the default encoder config with per-consumer profiles.

Polygon engine brought up to i_overlay 9.0.0. This changes output: the
ocean artifact key moves to `OCEAN_POLICY_VERSION` v5, so the world
ocean artifact must be rebuilt with `ocean-build`.

- Fixed the fragment splitter's column-border lookup (upstream issue
  87). Vertical edges on a column border - in practice the right edge
  of every tile clip on the largest ocean pieces - were not split where
  other edges ended on them. Denmark: 14 ocean tiles change, all inside
  the right-hand tile buffer.
- The fragment splitter no longer drops crossings and collinear overlaps
  whose rounded point or overlap start falls in a neighbouring column.
- Collinear output cleanup now runs after hole binding (upstream issue
  91). Cleaning first could leave two touching result shapes in a tie
  the binder cannot order, which panicked or attached a hole to the
  wrong shape.
- Snap-radius growth is capped at the i32 engine's limit and saturates.
- Bumped i_overlay (dev, the differential oracle) 8 to 9, hotpath 0.25
  to 0.27, mlt-core to 0.16. Dropped the unused `toml` dependency and
  moved `geo-types` behind the `mlt` feature, its only user.

Dependency refresh, verified output-neutral: fresh denmark locations
build passes the committed corpus digest unchanged.

- Bumped brotli 8 to 9, hotpath 0.23 to 0.25, mlt-core 0.12.7,
  pmtiles 0.24 (dev), and rust-version to 1.98.
- Fixed the one lint the new toolchain surfaced (`needless_range_loop`
  in the MVT merge pool-reclaim loop); no behavior change.

## 0.1.0

Initial release. Reads an OSM PBF and writes a PMTiles v3 archive carrying
the full Shortbread schema (26 layers, z0-z14).

### Output

- Full Shortbread 1.0 schema: all 26 layers, z0-z14, with paint-order
  ranking and per-layer zoom ranges.
- PMTiles v3 writer with Hilbert tile IDs, content deduplication, a
  streaming directory, and an in-place layout whose finalize step is a
  rename. The data section is 4K-aligned, so tiles can be served with
  `O_DIRECT` / `io_uring` without page-cache pollution; this is
  backwards-compatible with all PMTiles readers.
- Provenance block in archive metadata recording input identity, the full
  build config, ocean source key and toolchain versions. `Input` plus
  `Config` is the comparability contract between two archives.
- MVT output with gzip or brotli compression. MLT output exists behind the
  non-default `mlt` cargo feature and is not validated against clients.

### Geometry

- Integer polygon geometry engine used by ocean and OSM layers alike:
  early quantization to max-zoom pixel space (unclamped, antimeridian-safe),
  exact shift-round per-zoom rescale, rotation-invariant pin-aware integer
  simplification, and Simplify/Intersect topology ops over an in-tree
  boolean engine ported from i_overlay (which remains only as a
  dev-dependency differential oracle).
- Recursive tile-pyramid descent for all polygon emission, replacing
  per-zoom row bands, gap runs and per-tile boolean clips. Geometry shrinks
  geometrically with depth, and uniform subtrees short-circuit to canonical
  full-tile records.
- Polygons carrying more than 500 contours are partitioned by recursive
  bisection, because MapLibre's `classifyRings` clamps each classified
  polygon at 500 rings and silently drops the rest. Halves share their
  integer cut coordinate, so pieces abut exactly under nonzero fill.
- Shared boundaries between polygon features cannot open seams under
  simplification: vertices shared between ways are pinned through
  simplification at every zoom (via pbfhogg's injected shared-node pins
  or their runtime fallbacks). An earlier assemble-side seam-reconcile
  pass and its `--seam-reconcile-layers` flag were removed as redundant
  with this mechanism.
- Per-layer fanout caps (`--fanout-cap`) as the policy backstop for
  pathological features.

### Ocean

- Ocean input is `--ocean`, repeatable, and nothing is auto-detected: omit
  it and the archive has no ocean. Accepts zoom-ranged shapefiles
  (`z0-z14`, or the `z0-z7` + `z8-z14` pair) plus an optional precomputed
  artifact.
- `elivagar ocean-build` produces a durable world-ocean PMTiles artifact,
  built once per shapefile release. An extract then computes only the
  boundary band near its bbox edge and merges the artifact for the
  interior. The artifact key (shapefile hashes + policy version) is
  re-validated every run, and a stale artifact fails loud.
- The z0-z7 pass unions its source pieces before descent, eliminating the
  cross-cell seam wedges and min-area fragment drops that per-cell descent
  produced at low zoom.

### Pipeline

- Single-pass PBF read with parallel feature processing. Sorted PBFs use a
  compact in-RAM node store with FOR compression; unsorted input falls back
  to a flat mmap index behind size guardrails.
- `--locations-on-ways` support, auto-detected from the PBF header, plus
  consumption of pbfhogg's injected relation plan and exact shared-node
  pins when present. Both have first-class fallbacks for raw input.
- External merge sort partitioned by Hilbert tile-id range at write time,
  with parallel per-partition readers feeding a byte-budgeted claim window
  in assemble. Hot partitions split into tile-range pieces so one dense
  z14 block cannot stall the writer.
- Optional sort-chunk compression (`--compress-sort-chunks lz4|snappy`),
  intended for planet-scale runs where scratch exceeds RAM.
- `--skip-to ocean|sort|assemble` checkpoint resume, validating input
  identity, producer config and ocean source against the current run so a
  resume cannot blend two contracts into one archive.
- Bounded memory throughout: sort chunk budget, capped relation-block
  buffer with a verified spill path, mmap'd way index, and a dedup map
  capped at 1M entries.
- Packing-invariant way-block admission: concurrency is bounded by the
  thread count, with a raw-byte budget (`--way-budget`) as a safety net
  against individually huge blocks - upstream blob packing (8,000-element
  extracts vs planet's ~66,500) cannot throttle phase12.

### Tooling

- `elivagar verify` - container integrity, metadata schema, tile
  decompression, MVT structure, geometry command validation, layer
  coverage, ocean ring self-intersection checks.
- `elivagar inspect` - header, tile statistics, section layout, provenance
  and metadata.
- `elivagar svg` and `elivagar diag` - single-tile SVG rendering and ring
  winding diagnosis for visual inspection.

### Validated at

Planet, 2026-07-31: a 90.5 GB locations-on-ways PBF to a 58.7 GiB archive
in 571.7s on 16 cores / 30.5 GiB RAM, peak RSS 12.7 GB, 269.8M tiles
addressed and 52.2M unique. See `notes/planet-30gb-roadmap.md` for the
measurement record and the disclosures that belong with any comparison.
