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

## Planet assemble parallelism and memory

Open after the 2026-11-16 planet round (measurements in the "Planet
assemble and close" section of reference/performance.md).

- Re-measure planet assemble since workers read and encode their own
  slots (one worker per thread, no encoder threads, no raw batch slabs).
  The 2026-11-16 round saw about 17.6 of 24 cores with the writer waiting
  on batches; whether that, and the 9.2 GB assemble peak anon, survive the
  new shape is unmeasured.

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
