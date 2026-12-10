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

# Leftovers from moving the elivagar tooling out of brokkr

Small items left after the in-tree crates took over from brokkr's elivagar
commands.

## serde_json feature split recompiles the library

crates/corpus enables `serde_json/float_roundtrip`, while crates/lib and
crates/cli use plain `serde_json`. Under resolver 3, a `-p elivagar-corpus`
build (`brokkr run elivagar-corpus`) resolves serde_json with the feature
and every product build resolves it without, so serde_json and crates/lib
build in two variants: one extra library build when switching between the
corpus tool and a product build, not a rebuild per call (two back-to-back
`brokkr run elivagar-corpus` calls rebuild nothing). Fix: enable `float_roundtrip` on crates/lib's
serde_json too, so every graph agrees. The feature changes how the library
parses floats, so check what JSON crates/lib parses and run the corpus gate
before landing it.
