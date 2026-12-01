# Elivagar

Shortbread vector tile generator. Reads OSM PBF files and produces PMTiles v3 archives with 26 layers.

## Rules

### General rules

- Don't use gremlins! Em-dash, en-dash, strange quotes, whatever - they're all verboten.
- Don't remind the user of the rules. They wrote them, so they know them.
- The user can exempt you from any rule at any time.
- ./docs/ is the published VitePress site and is durable. Its pages are written for outside readers, so they say less than the internal documents and must never contradict them. See the docs site section below.
- ./reference/* is durable and lives on. Code comments may reference these. The site includes these files verbatim rather than restating them, so reference/* stays the single source of truth.
- ./research/* holds vendored source for related projects. It is gitignored host-local state, so which trees exist varies by host. Our own dependency there is `research/pbfhogg/` (Rust, our PBF reader and the injection/preprocessing counterpart). The Cargo registry copy of `i_overlay` 9.2.0 is the reference source for the in-tree polygon topology engine. The crate is also the dev-dependency differential oracle; its helper crates (i_float, i_shape, i_tree, i_key_sort) are likewise read from the registry at the versions `Cargo.lock` resolves for it. A host may also hold `research/iOverlay/`, an optional local checkout of upstream at whatever revision it was cloned; it carries the overlay source without the four helper crates, and the locked registry release, not that checkout, is the reference. Consult these directly when a task involves changing what pbfhogg injects into the PBF, or modifying the in-tree polygon topology engine. (The competitor sources, available for research, live here too: `research/planetiler/` (Java), `research/tilemaker/` (C++), `research/tippecanoe/` (C++), `research/stedsplakat/` (TypeScript/JSTS Overpass-to-SVG poster renderer).)
- When asked to write a plan or a specification, read `reference/technical-implementation-spec.md` first; it defines what such a document must contain.

### Bash rules

- Never read or write from `/tmp`. All data lives in the project.
- Never run raw `cargo`, `curl`, `pkill`. Use `brokkr`.
- Never run a built binary directly (`elivagar`, `elivagar-corpus`,
  `elivagar-devkit`, `elivagar-datasets`, `elivagar-tools`, or any other
  binary), even where a sandbox or allowlist permits it.
  Every run goes through `brokkr run` or `brokkr bench`: brokkr's machine-wide
  lock is what keeps a run from competing with builds and benches from other
  projects on this host.

## Brokkr tool

Invoked as `brokkr` from the project root (reads `./brokkr.toml` for project detection).

- `brokkr check [-- args]` - run clippy + tests. Supports `--features` and `--no-default-features`
- `brokkr env` - show environment info and dataset status with computed XXH128 hashes (copy into the `xxhash` field in `brokkr.toml`)
- `brokkr results` - table of recent results. `brokkr results [UUID]` - look up specific result by UUID prefix (shows full detail + hotpath report)
- `brokkr results [--commit X] [--compare A B] [--command CMD] [--param K=V] [--grep STR] [--grep-v STR] [--env K=V] [--top N] [--mode M] [--dataset D] [--meta K=V]` - query/compare runs. Typed rows from `.brokkr/results.db` print first, then this project's script-bench runs from the bench store (or results server). For bench runs: `--command` substring-matches the bench name; `--param NAME=VALUE` matches a bound param exactly (`--param dataset=denmark`; it excludes every typed row); `--grep`/`--grep-v` substring-match brokkr's argv, every child's argv, child env additions and captured env as `NAME=VALUE`; `--env` matches a captured variable exactly. `--mode`, `--dataset` and `--meta` apply only to the historical typed rows and exclude every bench run. `--compare A B` pairs bench runs by bench, params and measurement kind (timing, `--hotpath`, `--alloc` never pair with each other), clean-tree runs only, so a hotpath diff is a plain `--compare` of two `brokkr bench --hotpath` runs. `--top 0` shows all hotpath functions.
- `brokkr sidecar <UUID> --samples [--fields F1,F2] [--every N] [--phase P] [--range A..B] [--where EXPR]` - query sidecar /proc samples (JSONL, downsampled, per-phase, filtered); `--stat FIELD` for stats on one field
- `brokkr sidecar <UUID> --durations` - phase duration table from markers
- `brokkr sidecar --compare <A> <B>` - phase-aligned sidecar comparison
- `brokkr sidecar dirty` - inspect last failed/dirty run
- `brokkr clean` - reclaims free launch leases (a script-bench iteration's directory under `<scratch>/bench-iterations/` included, unless still borrowed), wipes and recreates the host scratch dir (`data/scratch`) through the reservation gate so a live bench iteration keeps it, and removes stale sidecar FIFOs and brokkr run-artefact trees. Never touches `.brokkr/results.db`, `.brokkr/sidecar.db` or the bench store. `--dry-run` lists without deleting. Elivagar's own leftovers (`data/tilegen_tmp`, `data/corpus-calibrands`, stale corpus-sort spill dirs whose owner pid is gone) and archive pruning belong to `elivagar-devkit clean`, run as `brokkr run clean` (below)
- `brokkr bench [NAME]` - run a registered script bench (see Elivagar commands); bare, it lists the benches
- `brokkr history [--command CMD] [--project P] [--failed] [--since DATE] [--slow MS] [-n N] [--all]` - query global command history (stored in `$XDG_DATA_HOME/brokkr/history.db`). Every brokkr invocation is recorded with timing, exit status, project, and git context. Works from any directory.

### Elivagar commands

brokkr's job here is measurement. Elivagar-specific tooling lives in this
workspace and brokkr only builds and launches it via `brokkr run`:

- `crates/lib` - the `elivagar` library
- `crates/cli` - `elivagar-cli`, the `elivagar` binary
- `crates/corpus` - `elivagar-corpus`: the corpus gate (`check`, `bless`,
  `render`, `render-manifest`, `rings`, `mutate`), `regress`, `stats` and
  `compare-tiles`, linking `crates/lib` by path. `--file` conflicts with
  `--commit` and `--variant`. `bless` commits digest, contract and leaves
  atomically through a roll-forward journal (`<corpus>/.bless-journal`):
  while one exists `check` and `render-manifest` refuse with exit 3, and the
  next `bless` replays it. `regress --json` keeps stdout pure JSON.
- `crates/devkit` - `elivagar-devkit`: `tilegen` and `ocean-build` plain runs,
  `archive` and `clean`. It reads brokkr.toml and its `brokkr.d/` includes,
  resolves git, and owns the durable archive store
  `data/tilegen/<dataset>-<variant>-<commit>.pmtiles`. tilegen names the
  archive from the commit recorded in the archive's own provenance, not the
  live HEAD, so `brokkr run --with-commit` builds land under their own name;
  its dry run shows that slot as COMMIT. Each subcommand is its own brokkr
  program (`brokkr run tilegen`, `ocean-build`, `archive`, `list`, `clean`);
  `tilegen` and `ocean-build` build elivagar as their declared peer. Devkit's
  `--dry-run` and `--host` follow the program name (for `clean`, `--dry-run`
  lists and removes nothing). It resolves hosts and data paths by brokkr's
  rules, held to them by brokkr's vendored conformance fixtures in
  `crates/devkit/tests/fixtures/brokkr-host/`: one host declared both as
  `[host.<name>]` and `[<name>]` is refused.
- `crates/datasets` - `elivagar-datasets`: downloads and dataset
  registration. `download <region>` (an alias such as `denmark` or a
  Geofabrik path such as `europe/france`) fetches the extract, reads its
  replication seq through pbfhogg, derives the `indexed` (pbfhogg cat) and
  `locations` (add-locations-to-ways: external index, inject-prepass,
  zstd:1) variants through pbfhogg's library, and appends the dataset tables
  to `brokkr.d/hosts/<host>.toml` as text - existing bytes untouched, rolled
  back on failure. `--no-derive` registers the raw extract alone. `register
  <dataset> <variant> <file>` hashes a hand-made file in the data dir and
  pins it as a variant of a registered dataset.
- `crates/tools` - `elivagar-tools`: installs the competitor toolchains the
  comparison benches run. `planetiler` (pinned Temurin JDK + Planetiler
  release jar), `tilemaker` (pinned tilemaker build, pinned
  shortbread-tilemaker config rewritten with absolute shapefile paths, and
  the 4326 ocean; the build needs the host packages tilemaker's
  docs/INSTALL.md lists: Boost filesystem and program_options, Lua 5.3,
  shapelib, sqlite3 and rapidjson dev packages), `ocean-4326` (the EPSG:4326
  ocean shapefiles, full downloaded, simplified reprojected with ogr2ogr).

```
# In-tree tools (plain runs, nothing measured or stored in results.db)
brokkr run tilegen [--dry-run]
           [--dataset D] [--variant V] [--tilegen BLOCK]
           [--skip-to ocean|sort|assemble]
brokkr run ocean-build [--dry-run]
brokkr run archive [--dataset D] [--variant V]
           [--commit H | --file P]       # prints the resolved archive path
brokkr run list [--dataset D] [--variant V]
                                         # the store, marking evict-next
brokkr run clean [--dry-run] [--archives [--keep N]]
# Corpus, regress, stats, compare (corpus dir defaults to corpus/<dataset>;
# resolver --variant defaults to raw)
brokkr run corpus check|bless|render|render-manifest|rings|mutate
           [--dataset D] [--variant V] [--commit H | --file P]
           [--corpus DIR] [...]
brokkr run corpus regress [--dataset D] [--variant V]
           [--commit H | --file P]
           (--against PATH | --against-commit H) [--against-variant V]
           [--raw-exact | --tol N --max-moved M ...] [--json]
brokkr run corpus stats [--dataset D] [--variant V]
           [--commit H | --file P]       # per-zoom tiles, distinct payloads, sizes
brokkr run corpus compare-tiles <file_a> <file_b> [--sample N]
# Archive inspection on an explicit path (get one from devkit archive)
brokkr run elivagar -- inspect|diag|svg|verify <path> [...]
# verify --unique-payloads checks each distinct payload once while still
# accounting for every addressed tile - the only tractable way to verify
# the run-heavy world ocean artifact. --geometry-stats adds ocean stats.
# Datasets and downloads
brokkr run datasets download <region> [--no-derive]
brokkr run datasets register <dataset> <variant> <file>
brokkr run datasets download-ocean
brokkr run datasets download-natural-earth
# Competitor toolchains, for brokkr bench planetiler / tilemaker
brokkr run tools planetiler|tilemaker|ocean-4326
# THE standing output gate: fresh denmark locations build + corpus digest
# check against the committed corpus/denmark/ baseline:
#   brokkr run tilegen --dataset denmark --variant locations
#   brokkr run corpus check --dataset denmark --variant locations
```

Measured runs are brokkr script benches: registered in
`brokkr.d/benches.toml` (its header comment is the layout and the rules a
bench follows), with the Lua in `benches/<family>/<name>.lua` and shared
modules in `benches/lib/`. brokkr's own options go BEFORE the bench name,
the bench's params after it; `brokkr bench <name> --help` lists the params
and their defaults, `brokkr man bench` documents the runner. There is no
suite: each bench runs on its own.

```
# Measured runs: brokkr options, then the bench name, then its params
brokkr bench [--iterations N] [--hotpath | --alloc] [--commit REF] [--dry-run]
             tilegen [--dataset D] [--variant V] [--tilegen BLOCK]
                     [--skip-to ocean|sort|assemble] [--stop MARKER]
brokkr bench [...] tilegen-mlt [the tilegen params]   # mlt feature build;
                   # --tilegen names a block with tile_format = "mlt"
brokkr bench [...] pmtiles-writer [--tiles N] [--runs N]
brokkr bench [...] node-store [--nodes M] [--ways K] [--random M] [--runs N]
                              [--build-only yes|no]
brokkr bench [...] planetiler [--dataset D] [--variant V] [--tilegen BLOCK]
brokkr bench [...] tilemaker [--dataset D] [--variant V]
brokkr bench --test        # the bench contract tests
```

The pmtiles-writer and node-store benches run the `crates/lib/examples`
programs, which print a stable `key=value` vocabulary the benches record.
planetiler and tilemaker (`benches/compare/`) need their toolchains
installed first with `elivagar-tools`; planetiler reads the full-resolution
ocean shapefile of the chosen tilegen block.

`--iterations` defaults to the bench table's setting (3 when absent) and the
result is the fastest iteration. `--hotpath` / `--alloc` build with the
bench's `hotpath_features` / `alloc_features` and require the marked child's
report; a profiled run pairs only with runs of the same class. `--tilegen`
picks the host's tilegen block (default `default`). `--skip-to` costs an
untimed setup run per iteration: a script bench keeps no state between
iterations, so each iteration first runs the same argv without `--skip-to`
up to the checkpoint, then times the resumed run - the checkpoint is always
the same commit, block and input. `--stop` ends the measured child at a
phase marker; under `--hotpath`/`--alloc` the stop's SIGTERM still yields a
report covering the run up to the marker (elivagar takes SIGTERM and SIGINT
on a signal thread that writes the report, then exits `128 + signo`; see
`crates/cli/src/signals.rs`).

The resolvers' `--commit` (devkit `archive`, corpus commands) picks which
archive to open, never which toolchain to build; `--file` is the escape hatch
for archives that are not dataset output, i.e. the world ocean artifact.

**`tilegen` has no pipeline flags**, in either spelling (`brokkr bench
tilegen` for measured runs, devkit `tilegen` for plain runs; both expand the
block into the same elivagar flags in the same order, the bench differing only
in its output path and an explicit `--tmp-dir` inside the iteration's
scratch). Ocean inputs, tile format, budgets and
geometry all live in a `[<host>.tilegen.<block>]` table (`default` unless
`--tilegen` names another) in the host's
`brokkr.d/hosts/<host>.toml`: either it is
explicit in the block, or it is not set. What remains on the command line is
the input axis (`--dataset`, `--variant`), the block choice, the measurement
mode, and the per-invocation resume point (`--skip-to`). To A/B a setting,
edit the block or add a second one - the bench run stores the whole block as
its bound param plus every child's argv, so `brokkr results` still tells the
arms apart after the fact.

That inversion is deliberate. A flag that can be omitted has a default
somewhere else, and this pipeline kept losing to exactly that: brokkr used to
stat `data/` for ocean shapefiles and pass whichever it found, so two runs of
the same binary on the same PBF could differ with nothing in the recorded
invocation saying how. `meta.*` kv pairs remain reserved for runtime
observations only; anything derivable from the invocation is not duplicated
there.

Two flags worth knowing: `brokkr bench --dry-run` checks the invocation
without building or running, which is how you sanity-check a queued script
before leaving it overnight; `--stop MARKER` (a tilegen param) ends the
measured child when that sidecar marker fires, for benchmarking one phase.

### Sidecar profiler

- Measured children of `brokkr bench` emit sidecar metrics. Read them with
  `brokkr sidecar <uuid>`. A plain `elivagar run` or devkit `tilegen` emits
  and stores no sidecar metrics.
- Reserve markers for the start and end of the four phases. Report other
  observations as counters, with `*_wait_ns` for stalls and `*_ns` for busy
  time. See `crates/lib/src/telemetry/` for the emitter contract; phase
  markers are the `telemetry::Phase` enum, so a fifth cannot be added by
  accident.
- See `reference/performance.md` for how to read the numbers.

With no selector, sidecar shows the per-phase summary. `--stalls` rolls up
blocking time, `--counters` shows application counters, and `--markers` shows
raw marker JSONL.

### Common flags

`brokkr bench` takes its own options before the bench name: `--iterations N`,
`--hotpath`, `--alloc`, `--commit REF` (build REF in a persistent worktree and
run it; the bench scripts are always the working tree's), `--dry-run`. There
is no `--force`: a run of a dirty tree is stored, marked dirty, listed with
`-dirty` by `brokkr results` and never compared (changes to `.md` files and
the root `brokkr.toml` do not count as dirty). `--verbose yes` is a bench
param that prints the child's captured output.

### brokkr.toml and brokkr.d/

- The config is the root `brokkr.toml` plus its `brokkr.d/` includes. See
  their header comments for the layout.
- Set tilegen pipeline options in `[<host>.tilegen.<block>]`. Tilegen infers
  no settings from the filesystem. See the module doc in
  `crates/devkit/src/tilegen.rs` for the host schema. Run elivagar processes
  one at a time.
- Register datasets and pin their hashes through `elivagar-datasets`.

## Scripts

Use `brokkr` for builds and benches, `crates/` for gate and devkit tooling, and the Node oracles in `scripts/validate/` with dependencies installed by pnpm from its own lockfile. Every oracle is a brokkr program named after its script, so it runs under the global lock: `brokkr run earcut-oracle <file.pmtiles> all`, never `node scripts/validate/...`. Programs live in `brokkr.d/programs.toml`; everything after the program name reaches it verbatim, with no `--`.

Each script's header comment is its manual: output format, calibration
history, known limitations.

- `earcut-oracle.mjs <file.pmtiles> [layer|all] [threshold] [--unique]` - GATE for MapLibre tessellation. Run with `all`: pass is 0 over threshold and 0 misattached on every polygon layer, and the script exits 1 otherwise. Run on any change touching geometry or MVT encoding.
- `ring-cap-census.mjs <file.pmtiles> [layer|all] [--unique]` - GATE for the MapLibre 500-ring clamp. Pass is 0 polygons over the cap. Run on changes that consolidate features.
- `boundary-line-oracle.mjs <file.pmtiles> [--only categories] [--census] [--min-extent N] [--strict]` - GATE for boundary lines: only the intra-feature and cross-feature duplicate categories gate (exit 1). Palindromes and spurs are ADVISORY.
- `line-edge-diff.mjs <a.pmtiles> <b.pmtiles>` - GATE for line-merging changes. Compares undirected edge sets below z14 and edge counts at z14, grouped by tile, line layer and decoded attribute tuple. Both archives must have run the line merger below z14. Pass is 0 changed groups.
- `feature-probe.mjs <file.pmtiles> <z> <x> <y> <layer> <featIdx>` - ADVISORY. One polygon feature as MapLibre sees it, for drilling into an earcut offender.
- `winding-probe.mjs <file.pmtiles> <z> <x> <y> [layer]` - ADVISORY. Per-ring winding in one tile.
- `layer-census.mjs <file.pmtiles> <z> <x> <y> [layer]` - ADVISORY. Layers, geometry types and attribute values in one tile.
- `zoom-overlay.mjs <file.pmtiles> <z> <x> <y> <detailZ> [layer] [-o out.svg]` - ADVISORY. Low-zoom fill against higher-zoom outline.
- `ring-grouping-oracle.mjs <file.pmtiles> -o <out.txt>` - GATE for the corpus classifyRings port: its dump must byte-match `brokkr run corpus rings --file <archive> -o <dump>` over a full denmark archive whenever ring-grouping code is touched (reference/corpus.md).
- `validate.mjs` / `roundtrip.mjs` - ADVISORY. vtvalidate structure checks and decode/re-encode round-trip; `roundtrip.mjs` is currently broken against the pinned `pbf` package (see its header).
- `line-probe.mjs <file.pmtiles> <z> <x> <y> <featIdx> <subIdx>` - ADVISORY. One boundary sub-line's vertices and spur apexes.
- `seam-probe.mjs <file.pmtiles> <z> <x> <y> [layer|all] [tolPx]` - ADVISORY. Exact versus near-miss shared edges between rings.
- `line-hausdorff.mjs <a.pmtiles> <b.pmtiles> <zmax> <minx,miny,maxx,maxy>` - ADVISORY, uncalibrated. Vertex-to-segment distance between two archives' line layers.
- `svg-roi.mjs <minx> <miny> <maxx> <maxy> <file.svg...>` - ADVISORY. SVG path edges touching a bbox, for comparing one region across archives.
- `tile-feature-diff.mjs <current.pmtiles> <comparand.pmtiles> [--point-min N] [--labels] [--quiet-polygons] [--tile z/x/y] [--dump]` - ADVISORY, uncalibrated. Every differing tile of two archives classed per layer as order-only or changed, with one line per changed feature, for adjudicating an intended output change.
- `overlay-diff.mjs [--rings] <overlay.svg...>` - ADVISORY. Edges changed per `regress --overlay` pair, and how many touch the visible tile.
- `overlay-rank.mjs <overlay-dir> [top]` / `overlay-rank.mjs --rings <overlay.svg> [pair]` - ADVISORY. Ranks `regress --overlay` pairs by fill-area change.

## Oracle discipline

A validator gates work only after it is calibrated in BOTH directions; until
then it is advisory, never blocking. Before promoting any new oracle to a gate:

- (a) it FIRES on a known-bad artifact - the defect it targets,
- (b) it CLEARS on a known-good artifact, or absent one, a defect-free control
  region, and
- (c) it measures the defect itself, or its correlation to the defect is
  demonstrated - including the null-hypothesis arithmetic ("what does a correct
  build score?") before any threshold is chosen.

The gates that have ever been authoritative here (earcut, boundary-line) share
three properties, and consumer-path decode is only the first: consumer-path
decode (read geometry the way MapLibre does), a CATEGORICAL defect with
near-zero base rate on good output (pass = count 0, and 0 is achievable), and
both-direction calibration. A gate that thresholds a CONTINUOUS quantity that is
legitimately large on good output is a false negative waiting to happen: the
ocean coverage measure did exactly this, reporting a working low-zoom ocean fix
as FAILED because any correct simplifier loses large sub-pixel coastline detail
versus a verbatim baseline. That case is why this rule exists; it was caught
only by the human visual check, so the visual check and earcut - not aggregate
area - are the standing ocean gates. (The `ocean-coverage` diagnostic
itself was deleted 2026-07-24, unfeedable after the `--no-ocean-simplify`
removal; the lesson outlives it.)

## Architecture

Cargo workspace with six crates:

- `crates/lib` (`elivagar`) - tile generation and archive library.
- `crates/cli` (`elivagar-cli`) - clap CLI, the `elivagar` binary and its integration tests.
- `crates/corpus` (`elivagar-corpus`) - corpus gate, regression and tile comparison tools.
- `crates/devkit` (`elivagar-devkit`) - brokkr.toml-aware tilegen and ocean-build drivers, archive resolution and cleanup.
- `crates/datasets` (`elivagar-datasets`) - dataset download, derivation and registration.
- `crates/tools` (`elivagar-tools`) - toolchain and ocean-input setup for comparison benches.

### Modules

Paths are relative to `crates/lib/src/`.

- `archive/` - PMTiles v3 I/O.
- `config.rs` - tile generation configuration types.
- `telemetry/` - sidecar FIFO protocol, typed phase markers and counters, allocator snapshots.
- `decode_error.rs` - shared decode errors.
- `diag.rs` - tile diagnostics.
- `emit.rs` - feature-to-sort-record emission shared by the way and relation paths.
- `geometry/` - projection, clipping, simplification, polygon emission and typed tile-local geometry (`tile_geom.rs`).
- `inspect.rs` - archive inspection.
- `mlt.rs` - MapLibre Tile encoding.
- `geometry/multipolygon/` - OSM relation graph assembly, longitude lifting, parity fill and labels.
- `mvt/` - Mapbox Vector Tile encoding and message reading.
- `node_index.rs` - node coordinate lookup.
- `ocean/` - ocean shapefile processing and artifact support.
- `pipeline/` - tile generation and ocean artifact build orchestration.
- `provenance.rs` - archive build and input metadata.
- `resources.rs` - memory and concurrency budgets.
- `shortbread/` - Shortbread schema and tag matching.
- `sort/` - external sort of feature records.
- `svg.rs` - SVG tile previews.
- `test_support.rs` - shared test helpers.
- `tile_detail.rs` - structural MVT decoding.
- `tile_model/` - borrowed layer model for assembly and the shared MVT command decoder for archive readers.
- `tiling.rs` - zoom ranges and Hilbert tile addressing.
- `verify/` - archive and tile validation.
- `way_index.rs` - way geometry lookup.
- `wire_format.rs` - sort record payload codec.

### Pipeline phases

- **phase12** - Read the PBF and checkpoint the OSM feature chunks.
- **ocean** - Produce ocean feature chunks from the configured shapefiles.
- **sort** - Flush chunks and prepare partition readers.
- **assemble** - Merge partitions, encode tiles and write the PMTiles archive.

### Rules that span modules

- Use the one MVT command-stream decoder in `tile_model/commands.rs` and the one MVT message reader in `mvt/message.rs`. Do not add another of either.
- Route all polygon emission through the `geometry/poly` pyramid.
- `ClosePath` leaves the delta cursor unchanged. In-crate round trips cannot catch a symmetric encoder and decoder violation, so the earcut oracle gates any geometry or MVT encoding change.
- Partition polygons over 500 rings because MapLibre clamps `classifyRings` at 500 rings per polygon.
- Use the ocean artifact only when explicitly named. Rotating it forces a corpus rotation.

## CLI

**`reference/cli.md` is the complete surface.** It is the reference; this
section covers only what a session reaches for most, and does not repeat the
flag lists - the duplicate list that used to live here is how `--ocean-tiles`
stayed undocumented for the two days it mattered.

### The rule

**Either it is explicit, or it is not set.** Nothing is inferred from the
filesystem. Ocean auto-detection was removed on 2026-07-14 because it put the
run's meaning in the filesystem instead of the invocation: `cli_args` records
the literal subprocess call, so no bench row could be classified after the fact
as artifact-active or computed, and a denmark archive was blessed as the
regress baseline while the artifact was silently absent.

### `elivagar run <INPUT> -o <OUTPUT> [flags]`

Ocean input is `--ocean <SPEC>`, repeatable; **omit it entirely for no ocean.**
Specs are `z0-z7:<shp>`, `z8-z14:<shp>`, `z0-z14:<shp>`, or `<file.pmtiles>`.
Shapefiles must partition z0-z14 as either `z0-z14` alone or the `z0-z7` +
`z8-z14` pair - the engine splits at z7/z8 and nowhere else, and any other
partition is rejected rather than silently rounded. The `.pmtiles` artifact is
a cache over the shapefiles, not a substitute: an extract computes its boundary
band from them and the artifact key is validated by re-hashing them, so the
artifact is rejected on its own. The production shape:

```
--ocean z0-z7:data/simplified-water-polygons-split-3857/simplified_water_polygons.shp
--ocean z8-z14:data/water-polygons-split-3857/water_polygons.shp
--ocean data/ocean-tiles.pmtiles
```

Everything else - budgets (`--sort-budget`, `--way-budget`,
`--dedup-cap`), formats (`--tile-format`,
`--tile-compression`, `--compress-sort-chunks`), geometry (`--fanout-cap`,
`--polygon-simplify-factor`), `--skip-to`, `--locations-on-ways`, `--threads` -
is in `reference/cli.md`.

### `elivagar inspect <FILE>`

Reads a PMTiles archive and prints header info, tile statistics, section
layout, provenance, and metadata (layer list with zoom ranges).

The provenance section is how you answer "was this archive artifact-active or
computed" and "is it comparable to that one". `Input` plus the whole of
`Config` is the comparability contract and is printed in full, not sampled -
a partial contract would let two archives differing in a fanout cap or the
simplify factor display identically. `Build`, `Effective` and `Resumed` are
diagnostic and must never be equality-gated.

For the standing gate, reporting became enforcement: `elivagar-corpus check`
compares the committed contract against this block before reading
content and refuses a mismatch with the field named. `elivagar-corpus regress`
reads nothing here by design - it diffs whatever two archives it is handed - so
for ad-hoc comparisons these lines let you refuse; nothing refuses for you.
The `elivagar` binary itself only prints the block; the comparison lives in
`crates/corpus`, which links the library.

Every way of having no contract names itself - `absent`, `unavailable`,
`invalid`, an uninterpretable schema, an `INCOMPLETE` contract - because
silence would read as nothing to report. Full detail in `reference/cli.md`;
the raw block via `scripts/dump-pmtiles-metadata.py`.

### `elivagar verify <FILE>`

Validates a PMTiles archive end-to-end: container integrity, metadata schema, tile decompression, MVT payload structure, geometry command validation, and layer coverage. Also checks ocean polygon rings for self-intersections. `--geometry-stats` prints per-zoom ocean-layer statistics (ring counts, max/p99 ring vertices, consecutive duplicates, full-tile fills). Exits 0 on pass, 1 on failure. Stops after 100 tile-level errors.

### `elivagar svg <FILE> -z <Z> -x <X> -y <Y> [-W width] [-H height] [-l layers] [-o output.svg]`

Renders tiles from a PMTiles archive as SVG. Supports single tiles or NxM grids (`-W`/`-H`, default 1x1). `--layers` filters to specific layers (comma-separated, e.g. `ocean,boundaries`). Decodes MVT geometry and draws each layer with a distinct color. Points render as circles, lines as stroked paths, polygons as filled paths with `nonzero` fill-rule (matching MapLibre and OpenLayers, which both fill nonzero; `evenodd` agrees only for well-formed alternating outers/holes and papers over exactly the ring-role bugs worth catching). Background is land-colored (`#f2efe9`). Grid lines drawn between tiles when width or height > 1. Output goes to stdout by default, or to a file with `-o`.

### The standing gate: `elivagar-corpus check`

**`reference/corpus.md` is the full methodology** - rotation adjudication,
contract semantics, digest modes, calibration discipline, limitations. The
terse version: for an output-neutral landing, build fresh and check -
`brokkr run tilegen --dataset denmark
--variant locations`, then `brokkr run corpus check --dataset
denmark --variant locations`.
Exit 0 passes; exit 1 names changed tiles; exit 2 is a contract refusal,
never a verdict; exit 3 is baseline trouble (damaged or stale baseline),
never a verdict on the archive. An intended output change rotates the
baseline with `brokkr run corpus bless --dataset denmark
--variant locations --rotate` inside the landing commit, adjudicated on the
corpus git diff. A landing with an explicit geometry tolerance gates on
`elivagar-corpus regress` with `--tol N --max-moved M` (the move budget is
mandatory - it defaults to 0 and `--tol` alone accepts nothing). Routine
checks are denmark-only.

The gate lives in `crates/corpus` (`elivagar-corpus`), linking `crates/lib`
by path. It owns the canonical hash, the digest fold, the contract gating
policy, the render core, and all verdicts; the `elivagar` binary has no
corpus or regress subcommands and never reads `corpus/`. (From the 2026-07-24
corpus redesign until the workspace split this was native brokkr code under
`brokkr pmtiles-corpus` and `brokkr regress`; the in-tree port keeps the same
flags and exit codes.) The baseline state (`corpus/<dataset>/`,
`corpus/style.toml`) is committed in this repo so rotations stay atomic with
their landings; `elivagar-corpus` is its sole reader and writer. The library
surface the corpus crate consumes:
the pmtiles reader (run-level raw access), the `tile_detail` MVT decoder
with selectable strictness, typed provenance in full, and the writer's
`add_run`/`set_metadata_verbatim`. Durable archives are named
`<dataset>-<variant>-<commit>.pmtiles` and the resolvers take `--variant`
(default raw; regress adds `--against-variant` for the comparand side);
a wrong variant fails loudly at resolution, before the archive opens.

### `elivagar-corpus regress` - the two-archive semantic diff

Spelled `brokkr run corpus regress ...`. This takes two explicit
archives, with no registry. It is the attribution
instrument (`--overlay` renders per-tile diff SVGs), not the standing gate; the
natural comparand source is
`data/tilegen/<dataset>-<variant>-<commit>.pmtiles`. What it
computes: a semantic diff of two PMTiles archives
(MVT + gzip only). Decodes every tile into a canonical form (layers sorted,
features sorted, merged-feature components sorted - erasing intra-layer
feature order, the one dimension the pipeline deliberately leaves
unconstrained across archives, and nothing else). Within-run record order is
total (chunk-independent sort and logical payload order in `crates/lib/src/sort/` +
the `paint_rank` methods on the kind enums in `crates/lib/src/shortbread/land.rs` and
`crates/lib/src/shortbread/streets.rs`), so two builds of the same commit are
byte-identical and never need this canonicalization; two builds of
*different* commits can still legitimately reorder features (e.g. a
paint-rank table change) without any semantic difference, which is what the
canonicalization tier continues to absorb. It then classifies:
tiles/layers added or removed, extent mismatches, missing/added features,
attr changes (bit-exact values), and matched-feature geometry moves split
into tolerance vs structural (component-count / ring-role /
hole-containment changes). Ocean features match geometrically (their ids
are synthetic). Exit 0 only if nothing structural; the report prints
per-zoom/layer counters and displacement percentiles. Design and gates
settled in the spec-5 output-regression landing (see git history).

For output-neutral changes, `--raw-exact` compares stored tile blobs at
every address in either archive. It skips semantic decoding and ignores
metadata, directory layout and provenance. Exit 1 reports the first
differing and missing tile addresses when present.

Comparing a locations archive against a raw build reports a six-figure
structural diff for two correct builds, as 2026-07-09 and 2026-07-14 showed.
The corpus gate refuses that comparison mechanically via its contract; regress
does not, so establish comparability from the provenance blocks (`brokkr
run elivagar -- inspect <path>`) before reading a verdict.

### `elivagar diag <FILE> -z <Z> -x <X> -y <Y>`

Diagnoses ocean polygon ring winding for a specific tile. Decodes MVT protobuf, finds polygon features across all layers, and prints per-ring vertex count, signed area, and winding direction (CW = outer, CCW = hole). Prints first/last 3 vertices for large rings, full vertices for small ones (≤6).

## Key conventions

- The global allocator is the system allocator, decided by measurement - do
  not reintroduce an allocator dependency without a fresh A/B (crates/cli/src/main.rs has
  the numbers; mimalloc and jemalloc lost at `98824b4`)
- `.unwrap()` forbidden by clippy - use `expect()` or propagate errors
- Cast lints are strict - annotate with `#[allow(clippy::cast_*)]` where needed
- Test fixtures live in `tests/fixtures/` (YAML files for Shortbread spec)
- **Test geometry must fit in one tile at the test zoom level.** World-spanning polygons (e.g. [0.1-0.9] Mercator) at z14 iterate 268M tiles and OOM the machine. If a test needs high zoom, use geometry confined to a single tile at that zoom.
- Env vars: no variable duplicates a flag or overrides one - a knob is a flag or an env var, never both. brokkr's `capture_env` in brokkr.toml matches `ELIVAGAR*`/`MALLOC*` and stores what it finds with the run, so an env-configured run is reconstructable from the results row. The set is `ELIVAGAR_ASSEMBLE_WORKERS`, `ELIVAGAR_ASSEMBLE_PARK_BUDGET`, `ELIVAGAR_ASSEMBLE_SPLIT_TARGET`, `ELIVAGAR_REL_BLOCKS_CAP`, `ELIVAGAR_LAYER_STATS`; full detail in `reference/cli.md`. In-session, `VAR=x brokkr ...` is blocked by the harness permission matcher, so use `scripts/envrun.sh VAR=x brokkr ...`.
- `ELIVAGAR_LAYER_STATS=1` - emits the per-layer per-zoom sort-stats firehose (`sort_layer_<name>_z<z>_records`/`_bytes`/`_fanout_p50`/`p95`/`p99`/`max`/`above_N`, ~800 counters). Off by default so `brokkr sidecar --counters` stays readable; the per-layer totals (`sort_layer_<name>_records`/`_bytes`) are always emitted. Leave it unset for timing runs because ocean processing does extra per-record collection before emitting the counters. Set it (it is inherited by the child through `brokkr`) for layer or fanout-cap analysis.

## Benchmarks

Baselines, benchmark machines, gate commands, discipline, and the rules for
reading hotpath/alloc/bench numbers live in `reference/performance.md`. That
document plus brokkr's bench store (read through `brokkr results`, which also
reads the typed-command history in `.brokkr/results.db`) is the measurement
record specs cite. The bench store is not in git: unless the host publishes to
a results server, it does not travel between machines, so capture the numbers
a spec quotes (per-phase timings, per-layer stats) into the spec or
`reference/performance.md` when they matter.

Typical loop, from a clean tree (a dirty one is stored but marked and never
compared):

```
brokkr bench tilegen --dataset denmark          # -> UUID, fastest of 3 iterations
brokkr results <uuid>                           # the run: params, measurement, children
brokkr sidecar <uuid> --human                   # per-phase RSS / IO / cores
brokkr sidecar <uuid> --stalls --human          # WAIT_ blocking-time breakdown
brokkr sidecar <uuid> --counters                # all ~900 metric counters
brokkr bench --hotpath tilegen --dataset denmark  # function-level timing report
brokkr bench --alloc tilegen --dataset denmark    # per-function allocation report
```

Never run two elivagar processes at once (shared `tilegen_tmp/` for plain
runs, conflicting hotpath feature flags) - the three modes go one at a time.

## Data

- `data/tilegen_tmp/` - elivagar's default `--tmp-dir`: sort chunks for plain runs, wiped by every full run (inside gitignored `data/`)
- `data/scratch/` - the host's brokkr scratch; bench iterations live under it, each with its own `--tmp-dir`
- Ocean shapefile not included - fetch with `brokkr run datasets download-ocean`, pass via `--ocean` flag

## Document folders

The standing layout, across every project. Three live folders plus one retired,
split by durability first, subject second.

| Folder | Contents | Rule |
|---|---|---|
| `reference/` | Durable in-repo reference for anyone working on or with the code - how the thing is built and why: `architecture.md`, `technical-implementation-spec.md`, `performance.md` (the durable record of measured numbers over time), invariants, protocol contracts | Citable from source as a source of truth. What it says must be true. |
| `docs/` | Durable in-repo documentation of how the thing is used - guides, CLI reference, the consumer-facing API surface. Sometimes exposed as a hand-edited VitePress gh-pages site | Same must-be-true rule. |
| `notes/` | Transient - work items (`todo.md`), future plans, hypotheticals, bug reports, research, analysis. Things that will die | No truth guarantee. Nothing durable cites it. |
| `plans/` | Retired | Plan documents are transient: they go in `notes/`. |

`reference/` and `docs/` are both durable and both binding. The difference is
subject, not audience: `reference/` covers how the thing is built and why - what
you need in order to change it safely - while `docs/` covers how it is used. A
developer or library consumer reads both. Where a project publishes a site,
`docs/` is what gets published; the folder means the same thing either way.
`notes/` is neither durable nor binding, which is the whole point of keeping it
separate: a document that may be wrong must not sit where a document that must
be right is expected.

The dependency direction is therefore one-way. `notes/` may cite `docs/` and
`reference/`; nothing durable may cite `notes/` - not a code comment, not
`docs/`, not `reference/`. A code comment must carry its full context, because
it outlives the note.

**Root-level convention files are exempt.** `AGENTS.md`, `CLAUDE.md`,
`README.md`, `LICENSE`, `CHANGELOG.md` and their kin are found by tooling and by
convention at the repository root, and stay there. These folders govern
documents we chose where to put, not files whose location is dictated.

In `notes/`, `docs/` and `reference/` alike, avoid citing source line numbers -
they drift fast.
