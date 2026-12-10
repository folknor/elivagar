# Changelog

## Unreleased

### Fixes

- `brokkr run tilegen --skip-to` preserves the checkpoint files required
  to resume a plain dataset build.
- A `brokkr run tilegen --skip-to` resume no longer replaces the full run
  stored in a clean archive slot of the same commit, the only build
  `corpus bless` admits; it is refused and left in scratch. Dirty slots
  keep the latest build.

### Performance

- The relation prepass no longer reads the whole input. Under pbfhogg
  0.7.0 its relations-only filter reads by position and skips the payload
  of every frame it rejects, so on an indexed input it reads the relation
  frames alone. On planet locations it finished in 2.8 s, where under
  0.6.0 the first way block waited 28.3 s for it; phase12 drops from 332
  to 299 s, one run each.
- Way blocks are counted and their injected pin bitmaps checked inside
  pbfhogg's block validation, from the ref count it already has, instead
  of a second walk that decoded every way's refs.
- New measurement knob `ELIVAGAR_PHASE12_READ_SPILL_LANES` caps the
  helper lanes of phase12 sort spills that start during the main read,
  with new counters `phase12_spill_read_*` and `phase12_spill_after_*`
  for spills, helpers wanted and granted, spills denied helpers, and
  spill time. On planet, keeping helpers during the read is 26 s faster
  in phase12 than running those spills alone, so the default is
  unchanged. Output does not depend on it.
- The low-zoom and high-zoom ocean passes run at the same time and share
  one spill budget, and the children of a large ocean cell are cut in
  parallel rather than one after another on one worker. World
  `ocean-build` drops from 16.9 to 13.2 s and artifact-active denmark
  from 2.65 to 2.32 s, one run and best of 3. Output is byte-identical.
  The ocean pass progress lines on stderr now name their pass and may
  interleave.
- Pyramid contour pools are bounded, and ocean worker scratch lives only
  as long as its pass. The ocean worker pools had been keeping every
  contour and shell recycled into them, about a million of each per
  worker on the world build, until the process exited. World
  `ocean-build` peak memory drops from 9.3 to 5.9 GB (wall 17.5 to
  17.1 s, one run each), with output byte-identical. New counters
  `ocean_parked_pool_bytes_z<Z>` and `ocean_parked_pool_bytes_max_z<Z>`.
- Computed ocean no longer sorts one record per fully covered tile. Full
  fills travel as tile-id spans that assembly appends to mixed tiles and
  writes as runs elsewhere. World `ocean-build` drops from 74 s to 18 s
  and 12.7 to 8.1 GB peak; output is byte-identical. Resume checkpoints
  from older builds are refused. New counters `ocean_fill_tiles` and
  `ocean_fill_spans`.
- Each distinct ocean shapefile pair is read once per run instead of two
  or three times. One scan yields the key hashes and per-block digests,
  and the passes parse only bytes verified against them, so the 1.25 GB
  full file is no longer rehashed and mapped whole at the high pass. A
  file that changes after the scan now fails at the first changed block
  the run reads, rather than at pass start.

### Output changes

- Output no longer depends on the host C library. Projection, inverse
  projection and ring area call a pure-Rust libm, and brotli costs use
  its portable floats. Two hosts on different glibc releases built
  different `way_area` bits from one commit. `way_area` values move in
  their last digits, some `water_polygons` regroup, and a few POI label
  points move. Resume checkpoints from older builds are refused.
- Closed-way label points are placed on the ring snapped to the z14 base
  grid, as relation labels already were, so a sub-unit change in
  projection no longer moves them. Most area labels in `pois`,
  `addresses`, `public_transport`, `streets_polygons_labels` and
  `water_polygons_labels` move by one unit; rings whose scanlines now tie
  exactly move further. Resume checkpoints from older builds are refused.
- `streets` and `street_polygons` order by Shortbread z-order (`layer`,
  bridge, tunnel, then class); features of different z-order no longer
  merge.
- `water_lines` order by `layer`, lowest first.
- `water_polygons_labels` and `boundary_labels` order by `way_area`,
  `place_labels` by `population`.
- `water_polygons` and `water_polygons_labels` carry `way_area`.
- Zooms follow Shortbread 1.0: mainline rail from z8 and service track
  from z10, `motorway_link`/`trunk_link` with their parent road,
  `natural=sand`/`beach` from z10, `capital=yes|4` places from z4.
- `vector_layers` advertises `water_polygons_labels` from z14 and
  `water_lines_labels` from z12.
- A closed way's `area` tag picks fill or line, as in Planetiler.
  Closedness is first ref equals last ref, not coincident coordinates.
- `--fanout-cap` counts each feature once across world copies and
  relation components.
- Antimeridian ways emit every world copy that reaches the world.
- Lines get the tile buffer, as polygons do.
- World-winding closed ways emit no fill or interior label.
- Boundary label `way_area` integrates edges exactly.
- Multipolygons assemble by node identity and fill by integer parity.
- Line merging is order-independent below z14.
- OSM lines and points share the polygon base grid.
- Polygon snapping changed: vertices move by about one unit where
  outlines cross.
- Rect-clip fixes for holes, overlapping pieces and self-crossings.
  A cut that splits a polygon keeps its holes on the fast clip when
  each hole's owner is certified, so fewer cuts reach the exact
  boolean and polygon bytes move. Ocean policy is v15; rebuild the
  ocean artifact.
- `pois` follows Shortbread 1.0's value lists exactly, and every listed
  category key is its own attribute, so a cafe that is also a bakery
  carries both `amenity` and `shop`. Values the schema does not list
  no longer make a POI, so an element tagged with nothing else listed
  keeps its address in `addresses`: among them
  `amenity=parking`, `charging_station`, `fuel`, `kindergarten`,
  `natural=peak`/`volcano` and `mountain_pass` (with their `natural` and
  `ele` attributes). Values it lists that were missing are added, among
  them `amenity=food_court`, `leisure=stadium`, `tourism=zoo`, and
  `playground`/`dog_park` under `amenity`. Every POI key reads its first
  occurrence: a repeated `office` key whose first value is not
  `diplomatic` no longer makes a POI.
- `buildings` carries Shortbread's `dummy=1` and no longer `height`,
  `min_height` or `building:levels`.
- `land` has no `natural=cliff` lines, and `quarry`, `meadow`,
  `orchard`, `vineyard`, `allotments`, `plant_nursery`,
  `greenhouse_horticulture`, `recreation_ground` and `village_green`
  start at z11, as Shortbread 1.0 gives them.
- `water_polygons` and `water_polygons_labels` give `waterway=riverbank`,
  and `natural=water` with `water=river`, kind `river` instead of
  `riverbank` and `water`.
- `sites` include `amenity=school`, and sports centres carry the published
  kind `sports_centre` instead of `sports_center`.
- A `boundary=disputed` relation marks its member lines disputed only when
  its `admin_level` is unset or 2 to 4, and a way's own `disputed=yes`
  now holds on an `area=yes` way drawn by its parent relations.
- `boundaries` lines come only from member ways of `type=boundary`
  relations, as in both reference generators. A relation of any other
  type no longer sets a member's level or dispute, and a way's own
  `boundary=administrative` and `admin_level` no longer draw a line.
- `water_polygons` and `water_polygons_labels` give `landuse=reservoir`
  and `basin` precedence over `natural=water`, `glacier`, `riverbank`,
  `dock` and `canal`. Resume checkpoints from older builds are refused.
- Shortbread 1.1 is available as `--profile shortbread-1.1`: `pois` adds
  `amenity=fuel` and `leisure=park` and reads `playground` and `dog_park`
  under `leisure` (addresses follow), `water_lines` and their labels add
  `waterway=drain` at z14, a disputed relation counts at `admin_level` 2 or
  4 or unset, `streets` carries `motorcar`, `bicycle`, `foot` and `horse`
  normalized to `yes`, `limited` or `no` from z13 on roads only, and
  `name_en`/`name_de` accompany a `name`. 1.0 tile payloads are
  unchanged; `config.profile` reads `shortbread-1.0` instead of
  `shortbread`.

### Breaking

- `elivagar run` requires `--profile shortbread-1.0|shortbread-1.1`; there
  is no default. `TilegenConfig` gains a required `profile`
  (`elivagar::shortbread::Profile`), and `Layer::fields` takes the profile.
  The profile is part of the producer config, so a resume refuses chunks
  built under the other one, and checkpoints from older builds are refused.
  Devkit and bench tilegen blocks must name `profile`; the devkit archive
  store admits `shortbread-1.0` builds only.
- `verify` checks field maps against the profile the archive records, and
  refuses provenance naming no known profile. An archive with no provenance
  may carry only layers whose fields every profile shares.

- `corpus bless` refuses a candidate unless its provenance records the
  elivagar build clean at a full commit id. A null or absent dirty flag,
  formerly a warning, and an `unknown` commit are now refused at the door.
- `corpus bless` refuses an archive built by a `--skip-to` resume, or one
  whose provenance lacks an explicit null `execution.resumed_from`: its
  chunks may come from another binary than the build it names. Bless from
  a full run.
- The build stamp reads its commit, dirty flag and source digest against
  one commit id and records all three unknown when HEAD moves during the
  read, so a checkout or amend mid-build can no longer pair one commit
  with another's content. A message-only amend now reruns the stamp.
- `archive::Archive::new` builds an archive over any `Source`, and
  `FileSource::new(File)` and `MemSource::new` build the shipped sources
  over a file or bytes the caller already holds (a memory map, say), so a
  server can keep every read of one archive on one inode. `MapSource` is
  gone: `MemSource<Mmap>` replaces it and keeps `memmap2` out of the API.
  `FileSource` reads by position, with no lock serialising reads.
- `BlobRef::length` is a `u64` and `TileRun::run_length` a `NonZeroU64`:
  the reader keeps directory lengths at the spec's full varint width
  instead of refusing anything past `u32`.

- The binary is the `elivagar-cli` crate (still installs `elivagar`);
  the `elivagar` crate is the library alone.
- `--assemble-budget` and the `assemble_budget` tilegen key are removed.
  `ELIVAGAR_ASSEMBLE_WORKERS` defaults to `--threads`,
  `ELIVAGAR_ASSEMBLE_SPLIT_TARGET` to 16 MiB.
- `PmtilesWriter::new_streaming` takes no `tmp_dir`; `add_tile_id` is new.
- `SortKey::new` and `SortKey::rank` use `u16`.
- `verify::PaintOrderError::UnknownStreetKind` is removed.
- `shortbread::LandKind::Cliff` is removed. The canonical `fields` of
  `pois` and `buildings` changed, so `verify` refuses archives written
  with the old maps.
- Sort chunk and checkpoint formats changed; `--skip-to` refuses older
  ones.
- `sort::SortPartitionReader::open` takes no `ChunkCompression`: every
  reader decodes with the codec its chunk's header was checked against
  when the `SortReader` was opened.

### Other

- Devkit stores a dirty build as `<commit>+dirty`, apart from the clean
  build of its base commit and windowed apart by retention, and refuses a
  build whose dirty flag is unknown. Resolution opens only an archive whose
  provenance is the build its name claims; with no `--commit` it opens the
  build of the working tree as it is, matched by source digest, so a stale
  dirty build is refused rather than checked.
- `archive::Archive::locate` answers one tile id from the cached root and
  the leaves on its path, validating each directory it visits and that the
  returned payload lies inside the source; the run's blob is relative to
  the tile data section, ready for the caller's own read.
- The reader decodes every gzip member of a directory or the metadata and
  refuses bytes left after a directory's last column. Tile payloads still
  decode their first member only.

- pbfhogg 0.7.0. A node or inline way location whose exact coordinate
  does not fit 32-bit E7 is now refused as input rather than wrapped,
  and a block with an out-of-range tag index is refused by pbfhogg when
  the block is read rather than at the element. Denmark output is
  unchanged.
- Blocks are routed by the exact set of element kinds pbfhogg records
  while validating them, not by the first field of each group. A
  ways-only block that a leading empty dense-node message labelled as
  nodes is now read instead of refused, and a block holding more than one
  kind is refused at decode, naming every kind it holds.
- A compressed sort chunk whose LZ4 or Snappy data the decoder rejects is
  now `ChunkStoreErrorKind::Corrupt`, so a `--skip-to` resume refuses it
  (exit 3) as the exit status table says, instead of failing unclassified.
  LZ4 frames are parsed by elivagar itself and must carry the descriptor
  the chunk writer emits and end in an EndMark at the frame's last four
  bytes; one to three stray bytes or an empty block before the mark were
  previously accepted when the records still decoded in full.
- Assembly opens each sort chunk once and reads every section through
  that handle, so it holds one file descriptor per chunk instead of one
  per merge source of every slot in flight. At planet the sort sources
  alone could reach about 9,600 descriptors, far past the common 1,024
  soft limit; they now take one per chunk, about 300. A store with more
  chunks than the descriptor limit still fails, naming the chunk it
  could not open. The denmark corpus is unchanged, split and unsplit.
- A PBF whose blob index data labels a relation block as another element
  kind is refused (exit 65). The relation prepass trusts that index and
  skipped such a block, so its boundary members silently lost their
  admin level, maritime and disputed attributes. New sidecar counter
  `phase12_prepass_ns` times the prepass.
- A streaming `PmtilesWriter` that fails to read back earlier output
  while verifying a dedup candidate now returns the error from
  `add_tile`, `add_tile_id` or `add_run` instead of storing the payload
  again as if it were new.
- Sort chunk spills sort on helper threads, at most one fewer than
  `--threads` per phase, and uncompressed chunks are also written from
  them; chunk bytes are unchanged. Denmark phase12
  drops by about a third. `sort::SpillCoalescer::with_write_lanes` sets
  the lane count for library callers; `new` keeps one lane.
- SIGTERM and SIGINT exit 128 plus the signal, after writing any
  profiling report.
- Provenance records `build.elivagar.source_xxh3_128`.
- Gzip above level 9 is a config error; brotli 11 is accepted.
- A PBF repeating a way id, or with out-of-range tag indices, is refused.
- The ocean artifact run reads only the directory leaves the extract
  needs.
- Past the dedup cap, split and unsplit archives are byte-identical.
- New sidecar counters: `full_fill_*`, `rect_clip_*`,
  `sidecar_fifo_dropped_lines`.
- Sidecar stamps are boot-clock microseconds since process start.
- The MLT encoder writes into mlt-core's `LayerWriter` directly.
- Planet builds are about 20% faster.
- Dev tools and Node oracles run as brokkr named programs
  (`brokkr.d/programs.toml`).
- Devkit selects hosts by brokkr's rules and refuses a host declared in
  both spellings.
- Past `ELIVAGAR_REL_BLOCKS_CAP`, raw input replays only its relation
  frames instead of re-reading the whole PBF.
- Raw input builds its node store on a worker pool and reads a way's
  node coordinates without decoding whole chunks; denmark raw runs in
  about 4.1 s instead of 5.7 s, output unchanged. `node_index` gains
  `NodeSegment`, `NodeSegmentBuilder`, `NodeStore::segment_builder` and
  `NodeStore::apply_segment`.
- Computed ocean spreads one large coastline piece's pyramid across all
  threads instead of preparing it on one. The world `ocean-build` ocean
  phase drops by about a fifth and its peak memory by about 30%; output,
  including the ocean artifact, is unchanged.

## 0.2.0 - 2026-11-15

### Output changes

- One label point per multipolygon relation, not per outer ring.
- Multi-source layers encode feature ids as `osm_id * 10 + type`.
- Centroid labels subtract holes; address points use point-on-surface
  for non-convex polygons.
- PMTiles headers carry the extract's bounds and center.
- Locations-on-ways extent covers every way's inline coordinates.
- Lines simplify at every zoom again (z0-z12 had carried z13 detail).
- Closed lines that simplify onto a chord are kept, not dropped.
- Matchers no longer give up on an unlisted value of one key.
- `kind=sports_center`; street polygon labels classify by `aeroway`.
- Building heights accept feet and inches.
- Multipolygon holes pair with the smallest containing outer.
- The line merger no longer splices through the tile buffer edge.
- Polygon engine brought up to i_overlay 9.0.0. Ocean policy moved
  through v5 to v8; rebuild the ocean artifact.

### Breaking

- `PipelineError` is opaque with `kind()`; exit codes follow one table
  (`reference/cli.md`): 2, 3, 4, 64, 65, 70, 74, and 1 for `verify`.
- `pmtiles_reader`/`pmtiles_writer` became `archive` with a typed
  `Header`; `TileId` in `tiling` owns Hilbert conversion.
- `SortKey` is a newtype; `PayloadRecord` became `PayloadRef`.
- `TilegenConfig` takes typed budgets, `OceanInputs`, `SimplifyFactor`
  and `FanoutCaps`; zero-means-default is gone, `-j 0` and
  `--dedup-cap 0` are refused.
- The archive writer takes its tileset via `set_tileset`;
  `VectorLayer` requires `fields`.
- Shortbread matching types are crate-private.
- Typed `DecodeError`, `ChunkStoreError`, `ArtifactRefusal` and verify
  findings.
- `--locations-on-ways` asserts the header feature; unsorted input needs
  `--allow-unsafe-flat-index` or `--force-sorted`.

### Other

- Malformed input, ocean shapefiles and mixed PBF blocks are refused
  (exit 65) instead of aborting or being dropped.
- Verify checks MVT structure strictly and field maps against the
  profile.
- One MVT message reader and one command decoder.
- Writers publish by renaming a fresh sibling file.
- Resume records split by producer; `--skip-to ocean` accepts a
  different ocean.
- Malformed env knobs fail the run.
- Narrowed zoom windows truncate rather than re-plan.
- Dependency bumps: pbfhogg 0.6, protohoggr 0.5, mlt-core 0.22, brotli 9.

## 0.1.0

Initial release: OSM PBF to PMTiles v3 with all 26 Shortbread 1.0 layers,
z0-z14.

- Integer polygon engine ported from i_overlay, with pyramid descent,
  pinned shared vertices and 500-ring partitioning.
- Ocean from explicit `--ocean` shapefiles plus an optional world
  artifact built by `elivagar ocean-build`.
- External sort partitioned by Hilbert range, bounded memory,
  `--skip-to` resume, optional sort-chunk compression.
- Provenance in archive metadata; `Input` plus `Config` is the
  comparability contract.
- MVT with gzip or brotli; MLT behind the `mlt` feature.
- `verify`, `inspect`, `svg` and `diag`.
- Planet (90.5 GB locations PBF) in 571.7 s on 16 cores, peak RSS 12.7 GB.
