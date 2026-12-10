# Todo

Things the project might do later. Not defects: each would make the project
claim something it does not claim today.

## `elivagar verify` for MLT and brotli archives

`verify` accepts only MVT + gzip archives, while the writer can produce MLT
(uncompressed) and brotli-compressed MVT. Verifying those would need a
decompressor chosen from the header, and for MLT a separate structural
validator, since the MVT command grammar checks do not apply. Surfaced by the
2026-10-28 design hunt; set aside at triage on 2026-11-04 as a new capability
rather than a fix.

## Shortbread 1.1 and opt-in extensions

The profile is exact Shortbread 1.0. Shortbread 1.1 (released 2026-08-17)
adds `amenity=fuel` and `leisure=park` to `pois`, moves `playground` and
`dog_park` to `leisure`, changes `streets` access attributes and
`name_<lang>` handling, and narrows disputed boundaries.
planetiler-shortbread produces 1.0 by default and 1.1 behind a flag;
shortbread-tilemaker main is 1.1. Opt-in extensions (peaks with `ele` as a
separate layer, 3D building heights, charging stations), which
planetiler-shortbread carries as named experiments, would be designed
together with any version switch, including how they route addresses.

Meanwhile the comparison bench pins a 1.1-line shortbread-tilemaker
(`crates/tools/src/tilemaker.rs`) against this 1.0 profile, so POI and
street counts there are not like for like.

## PMTiles `TileType` byte 6 for MapLibre Vector Tile

The PMTiles v3 spec assigns tile type byte 6 to MapLibre Vector Tile.
`archive::TileType` has no arm for it: a spec-conforming MLT archive from
another producer decodes as `Other(6)` (losslessly), and the writer records
MLT as `Unknown` with a metadata marker, so adopting byte 6 would change the
writer's output. Adding the arm would make the reader and writer claim the
current spec revision for MLT.

Reported by the elivagar#7 scout.
