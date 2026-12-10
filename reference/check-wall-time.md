# brokkr check wall time

What makes `brokkr check` slow in this repository, what was done about it,
and what to look at before adding to it. The audit followed the shapes
piners found (its `reference/brokkr.check.md`); measured on plantasjen, a
32-core host, in December 2026.

## Where the time goes

A warm check is the lints, clippy and the test phase. The test phase is
two parallel sweeps run one after another, `default` and `mlt`
(`brokkr.d/checks.toml`), and inside each the `elivagar` lib unit binary
holds most of the suite. Its wall time is the sweep's, so the check is fast
exactly when that binary is.

| State | Warm check | Test phase |
|---|---|---|
| Before the audit | 27.5s | 24.4s |
| After | 9.7s | 7.8s |

## What was changed

**The mlt sweep skips feature-independent hot tests.** It reran the whole
lib suite, so it cost as much as `default`. Its `skip` list names the
slowest tests no mlt cfg reaches; `default` proves them. Skipping rather
than selecting keeps a new test in both sweeps. The not-mlt refusal test
(`pipeline::tests::mlt_requires_build_support_before_input_or_scratch_access`)
is why the two sweeps cannot simply be folded into one mlt-on entry.

**The parallel budget is the core count.** brokkr's default, the L3 cache
domain, was 8 here, and the lib binary's thread claim is fixed at launch
below the budget, so it ran on 7 threads while most cores idled.

**The longest single test is split.** `differential_oracle_reused_engine_*`
checks one 2,000-case stream in quarters. Each quarter drives the one warm
engine from the seed through every case and consults the oracle only in its
range, so the engine state at every asserted case is that of one run. The
quarters replay the engine, so they cost more CPU in total than the single
test did; they pay off only because the budget leaves cores for them.

## What was measured and left alone

**Optimized test profile.** `[profile.test] opt-level = 1` with
dependencies at 0 halved the test phase, but the extra codegen ate most of
it: a check after a lib code edit went from 21.1s to 18.0s while a focused
`brokkr test` after the same edit went from about 1.4s to about 4s of
build per sweep. The edit loop runs the focused test more often, so the profile stays
at the default.

**Build identity.** `crates/lib/build.rs` stamps a content digest of the
whole tracked tree, less markdown and `.brokkr/results.db`, into the
library. Any other tracked edit, a comment in `brokkr.d/programs.toml`
included, recompiles the library and every crate depending on it, about
5s on a check. piners' fix, reading the identity only at executable entry
points, does not apply: the provenance struct is built in the library.
Excluding more paths from the digest would change what provenance's dirty
flag and digest claim, which is a provenance decision, not a check-time
one.

**Script checks before clippy.** The whole pre-clippy stage, both
`source-identity-*` script checks included, is about half a second.

## Before adding to the check

- A new slow test in a module the mlt feature does not reach belongs in the
  mlt sweep's `skip` list.
- A single test is the floor of the lib binary's wall time. Read the
  `--timings` head after adding a compute-heavy test; one that dominates
  should be split the way the oracle streams are.
- A new `[[check]]` entry runs after the others, never beside them, and
  adds its whole test phase to the check.
