# Todo

Things the project might do later. Not defects: each would make the project
claim something it does not claim today.

## `elivagar verify` for MLT and brotli archives

`verify` accepts only MVT + gzip archives, while the writer can produce MLT
(uncompressed) and brotli-compressed MVT. Verifying those would need a
decompressor chosen from the header, and for MLT a separate structural
validator, since the MVT command grammar checks do not apply. Surfaced by the
2026-10-28 design hunt; set aside at triage on 2026-11-04 as a new capability
rather than a fix. MLT validation would also bring its output under a
standing gate. The corpus baseline and earcut oracle currently cover MVT.

## Shortbread opt-in extensions and the profile's open edges

`--profile shortbread-1.0|shortbread-1.1` selects the published version
(`shortbread::Profile`). What that landing left open:

- Opt-in extensions (peaks and passes with `ele` as a separate layer, 3D
  building heights, charging stations), which planetiler-shortbread carries
  as named experiments recorded nowhere in its metadata. Here each would be
  a separate named opt-in on top of the profile, recorded in `config` beside
  `profile`, and designed with how it routes addresses (an element that
  becomes an extension feature is not a POI, so `addresses` keeps it unless
  the extension says otherwise). Not designed yet.
- A configurable `name_<lang>` list under 1.1. The text lets an
  implementation pick its list; this one is fixed at `en` and `de`.
- The devkit archive store keys slots by dataset, variant and commit, so it
  admits `shortbread-1.0` builds only (`archive_store::STORED_PROFILE`), and
  1.1 builds go through `brokkr bench`. Holding both needs the profile in
  the slot identity, its listing, retention and every resolver.
- The comparison bench pins a 1.1-line shortbread-tilemaker
  (`crates/tools/src/tilemaker.rs`) while the host blocks name 1.0, so POI
  and street counts there are not like for like until a 1.1 block is
  compared.
- Shortbread 1.2 is a draft (`shortbread-website/content/schema/1.2.md`,
  titled "1.2 DRAFT", created 2026-09-16 and last edited 2026-09-25 by that
  file's own history). Against 1.1 it moves the `streets` `link` attribute
  to 5+ and `service` to 10+, and nothing else. A profile for it waits for a
  release.

## PMTiles `TileType` byte 6 for MapLibre Vector Tile

The PMTiles v3 spec assigns tile type byte 6 to MapLibre Vector Tile.
`archive::TileType` has no arm for it: a spec-conforming MLT archive from
another producer decodes as `Other(6)` (losslessly), and the writer records
MLT as `Unknown` with a metadata marker, so adopting byte 6 would change the
writer's output. Adding the arm would make the reader and writer claim the
current spec revision for MLT.

Reported by the elivagar#7 scout.

## Documentation site

- [ ] Confirm that the GitHub Pages source is set to GitHub Actions, as
  required by the deploy workflow.
- [ ] Add a dedicated `favicon.svg`. The site uses `elivagar-logo.svg`.

## Tile output size

- [ ] Use tile-size diagnostics to identify where feature dropping is
  needed. The July 2026 planet run had 1 severe and 44 warning tiles, with
  a maximum of 1.08 MB at z14/13722/7013. Drop the least important features
  until the tile meets its budget, with a convergence invariant and
  profile-aware priorities at low zoom. See Tippecanoe #378, #340, #45 and
  #201.
- [ ] If tile size becomes a blocker, evaluate merging adjacent buildings
  at z13 against simplification or dropping small buildings at low zoom.
  Planetiler's `--building-merge-z13` benchmark showed about 37% higher
  runtime at planet scale. Its JTS union also had robustness issues on real
  data (Planetiler #700).

## Optional data and schema extensions

- [ ] Generate lake and river centerlines for label placement on elongated
  water features such as fjords and narrow lakes. Compare medial-axis,
  Voronoi and skeleton methods, and decide whether to run them during
  assembly or in a separate pass. See Planetiler #1137 for a centerline
  failure case.
- [ ] Enrich multilingual OSM names from Wikidata while giving OSM
  `name:*` tags precedence. See [Wikidata name enrichment](wikidata-name-enrichment.md)
  for the dump-based preprocessing and runtime join proposal.
- [ ] Evaluate Natural Earth for low-zoom lakes, glaciers and country
  boundaries. See [Natural Earth low-zoom layers](natural-earth-low-zoom.md)
  for the source scales and proposed transition to OSM.

## MLT readiness and tuning

- [ ] Validate end-to-end rendering in Nidhogg and MapLibre and document
  rollout guidance before enabling MLT by default.
- [ ] Add and validate per-tile compression. MLT currently writes
  uncompressed payloads.
- [ ] Measure MLT assemble CPU and archive size against MVT.
- [ ] Evaluate feature ordering for compression and size, including a
  `--no-mlt-feature-sort` option.
- [ ] Evaluate polygon-only pre-tessellation against rendering cost and
  archive size.
- [ ] Evaluate compression and encoding tuning, including shared
  dictionaries, with benchmarks to guide defaults.

## Non-Mercator tiling

Track PMTiles support for a CRS, MapLibre support for non-Mercator
rendering, or a concrete Nidhogg consumer need before pursuing
[OGC TileMatrixSet v2 support](non-mercator-tiling.md).
