# The output corpus: methodology

The complete methodology for elivagar's output baseline - what the corpus
is, why it replaced the pmtiles bless machinery, how the standing gate is
run, how a rotation is adjudicated, and what the gates are calibrated
against. `reference/cli.md` documents the command surface; AGENTS.md
carries the terse operational version; `reference/performance.md` holds
the calibration records. This document is the methodology those three
defer to.

## What it is

A git-committed, human-viewable, exhaustively-gated output baseline in
three tiers, all under `corpus/<dataset>/`:

1. **The digest gate** (tier 1, THE standing gate): a committed canonical
   content digest over EVERY addressed tile of a dataset build
   (`contract.json`, `digest`, and in leaves mode `leaves`). Categorical:
   pass is byte-equality of recomputed against committed hashes; fail
   names the zooms and tiles. Exhaustive detection, no sampling.
2. **The SVG corpus** (tier 2, the human layer): committed canonical SVG
   renders of a curated tile manifest (`manifest.toml`, `tiles/*.svg`,
   styled by `corpus/style.toml`). Text-diffable in git, viewable in
   Inkscape or a browser. This is where a human judges a rotation; it is
   deliberately NOT an independent detector - the digest subsumes its
   detection duty, and the SVG compare inside `corpus check` exists only
   as a staleness guard on the committed files.
3. **Overlay attribution** (tier 3, on demand): `elivagar-corpus regress` with
   `--overlay` renders per-tile diff SVGs -
   added and removed features in the two comparison colors, id-matched
   changed pairs drawn on both sides, per-key attribute old/new lines.
   Takes two explicit archive paths, no registry; the natural comparand
   source is the per-commit archives in `data/tilegen/`.

## Why it replaced the bless machinery

Ruling of 2026-07-15. The blessed archive was a machine-local binary
baseline outside version control, and that single property produced four
incidents in one week: the 07-09 rotation grind (regress ground 15+
minutes against a stale baseline because the de-facto one had been
rotated away), the 07-14 mis-bless (an artifact-absent archive blessed
while every gate passed), the un-gateable window (nothing could regress
against blessed from the provenance landing until the 07-15 re-bless),
and the stale-ocean-artifact incident (three days of pre-VW coastline
spikes served world-wide while landings gated against each other - a
chain with no anchor). A baseline in git is versioned with the code,
survives archive rotation by construction, travels to any machine, and
turns every rotation into a reviewable diff.

What was genuinely lost and accepted: regress-vs-blessed gave instant
attribution against a curated baseline archive. The digest detects but
attributes only to tiles; attribution needs a comparand archive - the
per-commit archives in `data/tilegen/` in practice, or a rebuild of the
old commit. Accepted because detection is the gate and attribution is a
debugging workflow.

## The standing gate

For an output-neutral landing:

```
brokkr run tilegen --dataset denmark --variant locations
brokkr run corpus check --dataset denmark --variant locations
```

(The gate is `elivagar-corpus`, the `crates/corpus` workspace member linking
`crates/lib` by path; the `elivagar` binary has no corpus subcommand. brokkr
only builds and launches it.)

Exit 0 is the pass. Exit 1 is a content mismatch and names the changed
zooms and tiles (`changed z x y ...` / `added` / `removed`). Exit 2 is a
refusal - invalid archive or a differing input/config contract - and is
never a verdict on content. Exit 3 is baseline trouble - a damaged
baseline (self-consistency failure, refused before any archive is read)
or a stale one (style/SVG staleness) - and is never a verdict on the
archive either; staleness is subordinate to the content verdict and can
never mask it, so a content mismatch always reports as exit 1 with
staleness alongside. Routine gating is
denmark-only, matching the standing gate policy; heavier datasets gate at
their own baselines if and when those are blessed.

A check on denmark takes seconds: cheap enough to run per landing.

For a landing that states an explicit geometry tolerance instead of
zero-diff, the gate is the two-archive diff with an explicit move budget:
`elivagar-corpus regress` with `--tol N --max-moved M`, verdict
read against the displacement percentiles stated in that landing's spec.
`--max-moved` is mandatory - `passed()` requires `tolerance_moved <=
max_moved`, which defaults to 0, so `--tol` alone can never accept a
tolerated move.

## Rotation: accepting an intended output change

A rotation is one commit, and the commit IS the bless:

1. Run `corpus check` on the new build; read the named tiles.
2. Adjudicate: use the changed-leaf names, the corpus SVG diffs, and
   tier-3 overlays against the previous commit's archive to decide the
   change is intended.
3. `brokkr run corpus bless --dataset denmark --variant
   locations --rotate` -
   rewrites contract.json, digest, leaves, and re-renders the manifest
   SVGs in the same command. Without `--rotate`, bless refuses to
   replace an existing baseline. Bless admits only a build recorded
   clean at a full commit id (provenance `build.elivagar` with `dirty`
   false and a 40- or 64-hex `commit`) from a full run (an explicit null
   `execution.resumed_from`), and refuses non-locations and
   non-MVT-gzip archives at the door. The digest, contract and leaves are committed
   together through a roll-forward journal, `<corpus>/.bless-journal`:
   a bless interrupted mid-write leaves the journal behind, `check` and
   `render-manifest` refuse with exit 3 while it exists, and the next
   `bless` replays it to completion before doing anything else.
4. Commit the resulting `corpus/` diff with the landing. The reviewable
   git diff - contract changes by path, leaf hash changes by tile, SVG
   changes by pixel-relevant geometry - is the human gate the old bless
   never had.

Rotating the ocean artifact, the style file, or any config in the
contract is a rotation like any other: `check` refuses on the changed
contract or style hash until the baseline is re-blessed, so drift is
loud, never silent.

## The contract

`contract.json` is written at bless time from the archive's provenance
block: the input identity (PBF xxh128 and variant features), the full config
contract (profile, zooms, tile format and compression policy, fanout,
simplification, and the resolved ocean identity), and
the input name plus the build block when present for diagnosis. When the
corpus has a manifest, the style file path and hash are also recorded.
`check` compares the input identity, config, and style hash before content and
refuses a mismatch with the field named. The input name and build block are
recorded but never equality-gated: renaming a PBF warns, a differing build
commit is recorded not refused. Elivagar's provenance extractor accepts a
missing build block as a complete input/config contract. The corpus crate's
separate contract reader still requires that member, so archives omitting it
are currently refused by the gate. Bless additionally requires the build to
be recorded clean at a full commit id: a dirty, unknown or absent dirty flag,
or an `unknown` commit, is refused, because the baseline names the build it
came from and that build must be reproducible from a commit. For the same
reason bless refuses a `--skip-to` archive, and one whose
`execution.resumed_from` is absent or not null: a resume assembles chunks an
earlier invocation wrote, perhaps under another binary, and `build` names
only the binary that resumed. A full run of the same commit yields the same
tiles, so the refusal costs a rerun, never a baseline. These are admission
rules at bless only; `check` still never gates on `Build` or the resume
point, which mirrors the provenance rule that `Input` plus `Config` is the
comparability contract while `Build` is diagnostic. Admission reads the
recorded provenance and does not prove it: `corpus mutate` copies metadata
verbatim, so a mutated copy of a blessable archive still passes.

The ocean identity follows the resolved mode: artifact mode carries the flat
artifact key, including `OCEAN_POLICY_VERSION`; computed mode carries the
source key for its shapefiles and zoom span. The standing denmark baseline is
artifact-active. Typed source-key composition preserves its flat artifact-key
schema, including explicit nulls for absent simplified inputs. Policy v7's
canonical clip crossings change output and invalidate older artifacts. Rebuild
the artifact and adjudicate a fresh Denmark build before rotating the corpus;
changing only the recorded policy version would mislabel the old baseline.

The strictness is a feature: an output-neutral config-schema change
refuses the comparison (contract.json changes while digest does not),
which forces the rotation commit to say so instead of letting two
incomparable baselines drift silently - the exact failure mode of the
2026-07-14 mis-bless. The MVT base compression level is in the contract
on the same terms: the digest is over decoded content, so a level change
refuses a comparison whose content is equal, and it rotates the baseline
explicitly rather than passing as a no-op.

Every `TilegenConfig` field is classified in or out of the contract at
one site, `provenance::ContractConfig::new`, which destructures the whole
config with no rest pattern, so a new setting does not compile until it
is classified. The fields left out are paths, the resume point,
resources and storage strategy, and node-store selection - none of which
changes what a consumer decodes, with the paths actually taken recorded
diagnostically in `effective`. Elivagar records the evidence and exports
no comparison of its own; which recorded fields refuse and which only
warn is the corpus crate's policy.

The run resolves this contract once into its private execution plan. Phase12
uses its producer settings, checkpoints serialize that same producer value,
and assembly records that same contract with the resolved ocean identity.

## The digest

One definition, two committed representations:

- **Leaves mode** (default; denmark): one line per canonicalized run - a
  maximal same-zoom span of tiles sharing one semantic content hash -
  plus per-zoom rollups and a root. Names every changed tile directly.
  Denmark: ~10.8 MB committed, a pure function of tile content, immune
  to writer dedup and run-structure churn (runs are zoom-split then
  merged by equal semantic hash).
- **Buckets mode** (planet-scale): z0-z7 tiles hash individually; z8-z14
  roll up under their z7 ancestor, with a bucket root (`broot`) as the
  integrity guard. Detection localizes to buckets; tile-level naming
  comes from tier 3 against a comparand archive. The rotation
  reviewability of bucket-mode baselines is weaker by construction and
  recorded as an open limitation.

Both modes carry internal self-consistency (recomputing rollups and root
from the committed rows) so a hand-edited or merge-damaged baseline
refuses before any archive is read.

The canonical hash (`streaming_tile_hash`, in `crates/corpus`,
shared between the gate and regress so both hold one
definition of "the same tile") covers tile addressing, layer names,
versions and extents, feature ids, attributes bit-exactly, and geometry;
it absorbs gzip bytes, layer/feature/attribute ordering, key/value-table
permutation, and multi-geometry component ordering. Shortbread gives
within-layer feature order meaning in some layers (paint ranks, the
descending label orders), so the corpus cannot see an order regression
there: `elivagar verify` checks those orders that output attributes
determine, and the `layer`-tag orders (`water_lines`, `streets`,
`street_polygons`) are pinned by source-to-wire tests only. Unknown fields error
at all four MVT message levels, and repeated packed tag/geometry fields
concatenate - each direction pinned by mutation tests in the corpus crate's suite
that assert the streaming hash and the detail decode path remain one
equivalence relation. Archive metadata, header bounds, and directory
layout are outside the digest. The provenance contract checks input and
producer config, and `elivagar verify` checks archive structure, directory
layout and tile payloads. Its typed `TileFinding` diagnostics retain coordinates
and a shared `Finding`; the first 100 are stored and `tile_error_count` counts
all findings. This cap does not stop traversal or suppress later read failures.
Operational reads abort verification instead of becoming negative findings;
container and metadata rejections carry `DecodeError` through `VerifyError`.
Neither validates geographic header bounds or
center. Assembly derives extract bounds and center from the checkpoint's
buffered data extent, converts them to WGS84, and the PMTiles writer rounds
them to E7; the world-ocean artifact retains world bounds. Header regression
checks cover those fields, and inspect displays their stored values.

The detail decoder groups polygon rings using the first nonzero-area ring's
winding as the exterior orientation and skips zero-area rings, except that
a feature's only ring is kept as an outer whatever its area - MapLibre's
classifyRings shortcut, which the ring-grouping oracle and the render core
also take, so the hash sees a lone degenerate ring the renderer receives.
MLT encoding reads ring roles from typed tile geometry and does not group
by winding. Ring area wraps from the last vertex
to the first, so an unclosed ring in tolerant decoding is measured as
MapLibre measures it. It preserves every other ring for hashing, without the
renderer's 500-ring clamp. This supports comparison with producers whose
exterior winding differs; structural strictness still checks the geometry
commands before grouping. Strict decoding also rejects a duplicate layer
name, extent or version field, as it does a duplicate feature id or type.

## The SVG corpus

The render core decodes MVT in wire order, groups polygon rings through
a verbatim integer port of MapLibre's classifyRings (self-calibrating
winding, zero-area skip, maxRings=500 clamp with stable area-descending
truncation), and emits canonical SVG: layers in committed style order,
features in the regress canonical total order, integer coordinates,
nonzero fill, XML-escaped, deterministic to the byte. Unchanged tiles
re-render byte-identical, so rotation commits only rewrite genuinely
changed files.

`corpus/style.toml` is the committed 26-layer style (layer +
attribute-value match, OSM-Carto-inspired colors); its hash is part of
the corpus contract. Layer order is paint order, bottom first, with
land below water_polygons so lakes are never occluded, and every
`LandKind` has an explicit fill (an elivagar unit test fails otherwise) so
no land feature
can render background-colored and read as missing (both fixed after the
2026-07-19 eyeball pass caught land painting over lakes and
near-invisible streets). Unstyled layers render magenta so schema drift
is visible, never silent. Style edits are digest-neutral rotations:
re-render via `corpus render-manifest`, commit.

The classifyRings port is kept honest by a differential oracle:
`brokkr run corpus rings --file <archive> -o <dump>` must
byte-match the output of `scripts/validate/ring-grouping-oracle.mjs`, an
independent Node implementation over the pmtiles and vector-tile
libraries. Both dumps follow PMTiles tile ID order, then MVT layer and
feature order. Run it over a full denmark archive whenever the
ring-grouping code is touched; its 2026-07-15 and 2026-11-28 readings were
byte-equal over every addressed tile. The f64/i128
equivalence it rests on holds for in-extent tile coordinates (sums below
2^53), which real archives satisfy.

The manifest is curated and append-only: representative classes (coast,
dense city, rural, boundary junction, island cluster, full-fill) plus
the hard-tiles ledger - every fixed visual bug drops its tile in.
Entries may pin layer subsets to keep dense tiles at review size. The
2026-07-15 seed is nine tiles including both stale-artifact spike tiles
and the R23 ClosePath class.

## Calibration and oracle discipline

Both gates are categorical byte-equality on deterministic output - no
thresholding of continuous quantities (the ocean-coverage
false-negative trap). Per the AGENTS.md oracle discipline they were
calibrated in both directions before rotation, and the instrument is
committed so recalibration is a command away:

`brokkr run corpus mutate <in> -o <out> --op
drop-tile|nudge-geometry|layer-version|regzip [--tile z/x/y]` produces
same-contract calibrands: the first three make a single-tile known-bad
(splitting shared directory runs so only the named tile changes), and
regzip is the byte-different semantically-equal known-good control. The
2026-07-15 readings (both recorded in `reference/performance.md`): all
three defects FIRE with the target tile named, regzip CLEARS through
both tiers, the self-check passes, and the pre-fix stale-artifact
archive refuses on `config.ocean.artifact_key.policy_version` - the
contract guard doing for the corpus what OCEAN_POLICY_VERSION does for
runs. Recalibrate (rerun mutate + check, plus the ring-grouping oracle)
whenever the corpus crate's gate code changes (the hash, the fold, the
gating policy, the render core, the diff) AND whenever the library's decode
surface changes (`tile_detail`, the archive reader, the provenance
schema) - the crate boundary is itself a trigger, since a semantic
decoder drift compiles clean on both sides and shifts every hash. The
calibrand suite is a unit test inside the corpus crate
(`crates/corpus/src/gate/corpus/mutate.rs`), so it re-runs against the
path-linked library on every `brokkr check`, whose default sweep names
the corpus package explicitly. A bare workspace test run does not reach
it: the workspace's default members leave the corpus crate out.

## Limitations, stated plainly

- **No baseline diff catches a defect already present in the baseline.**
  That is the stale-artifact incident's lesson and it applies to the
  corpus exactly as it did to blessed archives. The corpus's
  contribution to that class is making the baseline humanly reviewable
  at bless time and diffable forever after. Baseline-free gates such as
  the earcut and boundary-line oracles can catch inherited defects in
  the geometry they validate.
- The digest attributes to tiles (leaves) or buckets, not to causes;
  attribution needs a comparand archive via tier 3.
- Bucket-mode rotations are not exhaustively human-reviewable; the
  committed rows are opaque hashes. Open, accepted for planet scale.
- `elivagar-corpus regress` reads no contract by design - it diffs whatever two
  archives it is handed. Comparing across variants or configs produces
  six-figure diffs on two correct builds (2026-07-09, 2026-07-14);
  establish comparability from the provenance blocks first. The corpus
  gate refuses such comparisons mechanically; regress trusts you.

## Viewer geometry interpretation (the render core's ground truth)

Established against the earcut oracle's verbatim classifyRings and a
clean-room OpenLayers review; not restated anywhere else.

- Both viewers fill NONZERO. evenodd agrees only on well-formed
  alternating outers/holes and papers over exactly the ring-role bugs
  the corpus must catch.
- OpenLayers Canvas submits all of a feature's rings as subpaths of one
  path, nonzero rule; ring order irrelevant, only relative winding.
- MapLibre classifyRings self-calibrates: the first nonzero-area ring
  defines outer winding; matching-wound rings start polygons,
  opposite-wound become holes; zero-area rings are skipped; maxRings=500
  keeps the largest by area (sorting the clamped polygon's rings
  area-descending in the process). ~20 lines, derivable from the MVT
  spec.
- The one valid-input divergence: MapLibre's 500-ring clamp (OL keeps
  all rings). No single SVG matches both; the renderer emits the
  MapLibre clamp and flags the tile, never silently picks.
- Raster-only concerns (AA, joins, caps, label collision) live where no
  geometry bug does and are deliberately out of scope.

## Where the corpus machinery lives

`crates/corpus` (`elivagar-corpus`) OWNS the corpus machinery: the
canonical hash and canonicalization, the digest fold in both modes, the
contract gating policy, the canonical SVG render core and style machinery,
mutate, regress, compare-tiles, and the calibration suite. It links
`crates/lib` by path. The `elivagar` binary has no corpus or regress
subcommands and never reads this baseline; the library exposes the
decode surface (the `archive` reader with run-level raw access, the
`tile_detail` wire-order decoder with selectable strictness, typed
provenance in full, the writer's `add_run` and mutate-only
`set_metadata_verbatim`), and the corpus crate decides what the answers
mean.

History: the 2026-07-24 corpus redesign moved this adjudication layer out
of elivagar into brokkr as native code over the linked crate, spelled
`brokkr pmtiles-corpus ...` and `brokkr regress`. The workspace split
brought it back in-tree as its own crate, keeping the flags and exit
codes, so that brokkr only measures.

Archive read operations (including header decode and tile-contract checks)
and `tile_detail` decoders return `DecodeError`, with `kind()` and `locus()`.
`DecodeErrorKind` distinguishes malformed bytes, unsupported formats, OS I/O
and opaque failures; `source()` retains the original decoder or I/O cause.
`inspect`, SVG rendering and diag return `PipelineError` and preserve this
classification. Conversion into `std::io::Error` retains the typed cause for
adapters. Directory encoding and writer configuration keep their I/O surface.


The command surface is `brokkr run corpus check|bless|render|
render-manifest|rings|mutate|regress|compare-tiles` (regress is two-archive
with a required comparand), with the resolution front end
(`--dataset`/`--variant`/`--commit`/`--file` over
`<dataset>-<variant>-<commit>.pmtiles` names; regress adds
`--against-variant`; corpus directory `corpus/<dataset>`, anchored at
the git root). The baseline state stays committed in elivagar's repo -
rotation atomicity and review prominence require it - with
`elivagar-corpus` as its sole reader and writer.

Use `regress --raw-exact` to verify a byte-preserving change. It compares
the stored blob at every tile address present in either archive, using
run spans to share work. It skips semantic hashing and decoding and compares
neither metadata nor directory layout. Exit 0 means every address has identical
stored bytes. Exit 1 reports the counts and the first differing and missing
tile addresses when present. Exit 3 means the comparison could not complete.

## History

Designed and landed 2026-07-15, the same day the stale-ocean-artifact
incident supplied the motivating case. Spec commits `ecef3b8` (digest
gate), `8161ed7` (render core + corpus), `badcaa0` (teardown); landings
`a8c4f84`/`340215a`, `41a953a`/`cb65c2f`, `8b7c4a0`. The full design
record - surveys, review consolidations, calibration bookkeeping - lives
in those commits' documents in git history.
