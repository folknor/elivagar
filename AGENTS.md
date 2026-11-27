# Elivagar

Shortbread vector tile generator. Reads OSM PBF files and produces PMTiles v3 archives with 26 layers.

## Rules

### General rules

- Don't use gremlins! Em-dash, en-dash, strange quotes, whatever - they're all verboten.
- Don't remind the user of the rules. They wrote them, so they know them.
- The user can exempt you from any rule at any time.
- ./docs/ is the published VitePress site and is durable. Its pages are written for outside readers, so they say less than the internal documents and must never contradict them. See the docs site section below.
- ./reference/* is durable and lives on. Code comments may reference these. The site includes these files verbatim rather than restating them, so reference/* stays the single source of truth.
- ./research/* holds full vendored source for related projects, readable from any agent sandbox. Two are our own dependencies, not competitors: `research/pbfhogg/` (Rust, our PBF reader and the injection/preprocessing counterpart) and `research/iOverlay/` (the reference source the in-tree polygon topology engine used for Simplify/Intersect was ported from; i_overlay itself is now only a dev-dependency, the differential oracle that gates that engine). Consult these directly when a task involves changing what pbfhogg injects into the PBF, or modifying the in-tree polygon topology engine. (The competitor sources, available for research, live here too: `research/planetiler/` (Java), `research/tilemaker/` (C++), `research/tippecanoe/` (C++), `research/stedsplakat/` (TypeScript/JSTS Overpass-to-SVG poster renderer).)
- When asked to write a plan or a specification, read `reference/technical-implementation-spec.md` first; it defines what such a document must contain.

### Bash rules

- Never read or write from `/tmp`. All data lives in the project.
- Never run raw `cargo`, `curl`, `pkill`. Use `brokkr`.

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
- `brokkr clean` - reclaims free launch leases (a script-bench iteration's directory under `<scratch>/bench-iterations/` included, unless still borrowed), wipes and recreates the host scratch dir (`data/scratch`) through the reservation gate so a live bench iteration keeps it, and removes stale sidecar FIFOs and brokkr run-artefact trees. Never touches `.brokkr/results.db`, `.brokkr/sidecar.db` or the bench store. `--dry-run` lists without deleting. Elivagar's own leftovers (`data/tilegen_tmp`, `data/corpus-calibrands`, stale corpus-sort spill dirs whose owner pid is gone) and archive pruning belong to `elivagar-devkit clean` (below)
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
  its dry run shows that slot as COMMIT. A global `--dry-run` goes before the
  subcommand (for `clean` it lists and removes nothing).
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
brokkr run --with elivagar elivagar-devkit -- [--dry-run] tilegen
           [--dataset D] [--variant V] [--skip-to ocean|sort|assemble]
brokkr run --with elivagar elivagar-devkit -- [--dry-run] ocean-build
brokkr run elivagar-devkit -- archive [--dataset D] [--variant V]
           [--commit H | --file P]       # prints the resolved archive path
brokkr run elivagar-devkit -- [--dry-run] clean [--archives [--keep N]]
# Corpus, regress, stats, compare (corpus dir defaults to corpus/<dataset>;
# resolver --variant defaults to raw)
brokkr run elivagar-corpus -- check|bless|render|render-manifest|rings|mutate
           [--dataset D] [--variant V] [--commit H | --file P]
           [--corpus DIR] [...]
brokkr run elivagar-corpus -- regress [--dataset D] [--variant V]
           [--commit H | --file P]
           (--against PATH | --against-commit H) [--against-variant V]
           [--tol N --max-moved M ...] [--json]
brokkr run elivagar-corpus -- stats [--dataset D] [--variant V]
           [--commit H | --file P]       # per-zoom tiles, distinct payloads, sizes
brokkr run elivagar-corpus -- compare-tiles <file_a> <file_b> [--sample N]
# Archive inspection on an explicit path (get one from devkit archive)
brokkr run elivagar -- inspect|diag|svg|verify <path> [...]
# verify --unique-payloads checks each distinct payload once while still
# accounting for every addressed tile - the only tractable way to verify
# the run-heavy world ocean artifact. --geometry-stats adds ocean stats.
# Datasets and downloads
brokkr run elivagar-datasets -- download <region> [--no-derive]
brokkr run elivagar-datasets -- register <dataset> <variant> <file>
brokkr run elivagar-datasets -- download-ocean
brokkr run elivagar-datasets -- download-natural-earth
# Competitor toolchains, for brokkr bench planetiler / tilemaker
brokkr run elivagar-tools -- planetiler|tilemaker|ocean-4326
# THE standing output gate: fresh denmark locations build + corpus digest
# check against the committed corpus/denmark/ baseline:
#   brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark --variant locations
#   brokkr run elivagar-corpus -- check --dataset denmark --variant locations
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

Every child of a `brokkr bench` run (timing, `--hotpath` or `--alloc`) has
`/proc/{pid}/{stat,io,status}` sampled at 100ms intervals AND its phase
markers plus application counters read from a FIFO. All of it is stored with
the bench run in brokkr's bench store, not in the git-tracked
`.brokkr/results.db`, and is preserved even if the child is OOM-killed.
`brokkr sidecar <uuid>` reads one child's record through the views below.
(Runs of the superseded typed commands keep theirs in the local-only
`.brokkr/sidecar.db`, read by the same command.)

brokkr creates the FIFO, sets `BROKKR_MARKER_FIFO` in the child's environment,
and drains it on a background thread. Two line formats share the FIFO:
- Markers: `{timestamp_us} {NAME}\n`
- Counters: `{timestamp_us} @{name}={value}\n` (value must parse as i64 or the
  line is dropped - there is no string/categorical counter channel)

Emission lives in `crates/lib/src/debug.rs` (`emit_marker`, `emit_counter`,
`emit_counter_u64`/`_usize`, `emit_alloc_boundary`) - OnceLock fd
caching, O_NONBLOCK, silent no-op when `BROKKR_MARKER_FIFO` is unset. That means
the metrics are visible ONLY through `brokkr sidecar <uuid>` after a measured
run: a bare `elivagar run` or devkit `tilegen` emits none of them (a plain
run stores nothing and attaches no sidecar).

What elivagar emits:
- Phase boundary markers, and ONLY these: `PHASE12_START/END`, `OCEAN_START/END`,
  `SORT_START/END`, `ASSEMBLE_START/END`. Markers are reserved for phase
  boundaries - the marker-consuming views (default summary, `--durations`,
  `--phase`) each treat a marker as a segment boundary, so keeping the stream to
  ~4 boundaries is what keeps those views compact.
- `<category>_wait_ns` cumulative stall counters (`crates/lib/src/debug.rs`: the `WAIT`
  static plus the `wait_span` RAII guard). One per blocking category
  (`sort_chunk_write`, `assemble_partition_batch`, `assemble_encode_input`,
  `pmtiles_write`, ...); each `wait_span` adds its measured nanoseconds to the
  category atomic on drop, and `emit_wait_counters()` flushes the totals once at
  end of run, draining them to zero. `pipeline::run` also resets the debug and
  ocean counter sets at entry so a failed sequential call cannot leave totals
  for its successor. These counters remain process-global; concurrent calls
  are unsupported. Blocking time is an accumulated quantity, not a boundary, so it
  belongs in the counter channel - a per-event marker would flood the phase
  views. brokkr's `--stalls` rolls up every `*_wait_ns` counter (max per name,
  since they are cumulative) as a fraction of wall.
- `phase12_*_ns` actor busy counters (`crates/lib/src/debug.rs`: the `BUSY` static,
  same `wait_span` guard, flushed by the same `emit_wait_counters()`). Busy
  time on phase12's actors - ordered-consumer node-block work and
  drain-thread result handling are serial-stage time; plan build and the
  relation tail run inside rayon, so read those two as summed thread-time.
  The `_ns`-without-`_wait` suffix keeps them out of `--stalls`; paired with
  the wait counters they split each actor into busy vs blocked.
- `malloc_held_<boundary>` / `malloc_live_<boundary>` at each phase boundary:
  glibc heap accounting via `mallinfo2` (held = arena + hblkhd, live =
  uordblks + hblkhd; held minus live is allocator retention). RSS/peak
  RSS/faults are already covered per phase by the /proc sampler, so the one
  number worth pulling from the allocator is what it holds versus what the
  program holds. Sidecar rows from before 2026-07-15 carry
  `mi_commit_<boundary>` / `mi_peak_commit_<boundary>` instead: the binary
  was mimalloc-allocated then (mallinfo2 was a dead signal under it), and
  those counters read mimalloc's committed bytes via `mi_process_info` -
  the signal that exposed the 07-14 scratch-retention regression before
  mimalloc lost the post-fix allocator A/B and was removed.
- Coarse metric counters: `total_ms`, `phase12_ms`, `ocean_ms`, `phase3_ms`,
  `assemble_ms`, `features`, `tiles`, `unique_tiles`, `output_bytes`,
  `peak_rss_kb` + per-phase rss, `tile_format`/`tile_compression` (enum ints:
  format 0=mvt/1=mlt, compression 0=gzip/1=brotli), ocean input
  (`ocean_shapes`/`_shapes_hit`/`_pieces`/`_shapefile_bytes`) plus the
  low-zoom union gauge (`ocean_union_ns`, `ocean_union_input_pieces`/
  `_input_vertices`, `ocean_union_shapes`/`_output_vertices`), sort merge
  (`sort_merge_bytes`, `sort_merge_max_fanin`), plus dedup, oversize, and
  missing-ref stats. This is the ~100-counter set that a bare measured run emits.
- The per-layer per-zoom firehose (`sort_layer_<layer>_z<z>_records`/`_bytes`
  /`_fanout_p50`/`p95`/`p99`/`max`/`above_N`, ~800 counters) is gated behind
  `ELIVAGAR_LAYER_STATS`. Left off, `--counters` stays readable; set it when
  doing layer or fanout-cap analysis. The per-layer totals
  (`sort_layer_<name>_records`/`_bytes`) are always emitted.

pbfhogg, used as the PBF reader, emits its OWN counters into the same FIFO
(`pipeline_decode_tasks`, `pipeline_reorder_high_water`, and its own
`pipeline_*_wait_ns` stall counters). They show up in `--counters` alongside
elivagar's, and because `--stalls` rolls up any `*_wait_ns` counter, pbfhogg's
decode-pipeline stalls appear there too - one stall view, both projects.

Query with `brokkr sidecar <uuid>` (JSONL by default, `--human` for tables):
- (no selector) - per-phase summary: duration, peak RSS/anon, disk IO, avg cores
- `--durations` - phase START/END pair timings (the four phases; no WAIT noise)
- `--stalls` - `*_wait_ns` counters as a fraction of wall, biggest first. The
  fraction may exceed 100%: a category's counter is summed across concurrent
  threads, so e.g. 430% reads as "on average ~4.3 threads blocked here."
- `--counters` - application counter values over time
- `--markers` / `--samples` - raw marker or /proc-sample JSONL
- `--stat <field>` - min/max/avg/p50/p95 for one sample field (`rss`, `anon`,
  `majflt`, `rd`, `wr`, ...)
- `--compare <a> <b>` - phase-aligned comparison of two runs

### Common flags

`brokkr bench` takes its own options before the bench name: `--iterations N`,
`--hotpath`, `--alloc`, `--commit REF` (build REF in a persistent worktree and
run it; the bench scripts are always the working tree's), `--dry-run`. There
is no `--force`: a run of a dirty tree is stored, marked dirty, listed with
`-dirty` by `brokkr results` and never compared (changes to `.md` files and
the root `brokkr.toml` do not count as dirty). `--verbose yes` is a bench
param that prints the child's captured output.

### brokkr.toml and brokkr.d/

The root `brokkr.toml` holds only project-wide settings (`capture_env`,
`[bin]`, `[cargo_env]`) and an `include` list. The rest is split under
`brokkr.d/`: `checks.toml` (check sweeps and test settings), `lints.toml`
(text lints and script checks), and one `hosts/<host>.toml` per host holding
its paths, drives, tilegen contract and datasets. A host file looks like:

```toml
[<host>]
data = "data"
scratch = "data/scratch"

# The tilegen contract. Everything the tilegen bench and devkit `tilegen`
# pass to elivagar comes from here; there are no override flags. Paths are
# relative to `data`.
[<host>.tilegen.default]
ocean = [
    "z0-z7:simplified-water-polygons-split-3857/simplified_water_polygons.shp",
    "z8-z14:water-polygons-split-3857/water_polygons.shp",
    "ocean-tiles.pmtiles",
]

[<host>.datasets.denmark]
origin = "Geofabrik"
download_date = "2026-02-20"
bbox = "8.0,54.5,13.0,58.0"

[<host>.datasets.denmark.pbf.raw]
file = "denmark-raw.osm.pbf"
xxhash = "aa5bb865..."
seq = 4704
```

- `tilegen.default` - the pipeline contract, per host. `ocean` is the repeatable
  `--ocean` spelling from `reference/cli.md`: zoom-ranged shapefiles plus an
  optional `.pmtiles` artifact. Omit `ocean` entirely and the run has no ocean.
  Drop the `.pmtiles` line for an artifact-absent arm; `brokkr results --grep`
  separates the arms afterwards, because the resolved value is in `cli_args`.
- `pbf.<variant>` - PBF files keyed by variant name. `--variant` selects (default: `raw`).
- `--dataset denmark --variant locations` - elivagar auto-detects `LocationsOnWays` from the PBF header. That detection reads the header, not the filesystem, and survives on purpose: it is a property of an input that is itself named explicitly and hashed into provenance. `elivagar inspect` prints the header features it found.
- `xxhash` - XXH128 file hash. Run `brokkr env` to see computed values.

- Datasets are registered with `elivagar-datasets download <region>`, which
  writes the raw, indexed and locations tables with `xxhash` and `seq`
  filled in; `elivagar-datasets register` pins a hand-made variant.
- `scratch` is the host's brokkr scratch drive, `data/scratch` on every host.
  Bench iterations live under it (`bench-iterations/` there, each removed when
  its iteration ends), deliberately outside elivagar's own `--tmp-dir`
  (`data/tilegen_tmp`, the default for plain runs), which every full run wipes.

Bench results go to brokkr's bench store - the per-user `bench.db`, or the
results server when `results_server` is set - not to the git-tracked
`.brokkr/results.db`, which holds the typed-command history. `brokkr results`
reads both. A bench run stores, per arm, its bound params (the whole tilegen
block included), its measurement (the fastest iteration's elivagar child
wall, launch to reap, or the hotpath/alloc report), every child's argv,
ending, /proc samples and marker FIFO records, and its stderr's tail. Every
attempted run is stored, failed and dirty ones included; dirty runs are
marked and never compared. Timing, `--hotpath` and `--alloc` runs pair only
within their own class.

**NEVER run two elivagar processes at the same time.** Plain runs share `data/tilegen_tmp/` (causes crashes), and hotpath uses conflicting cargo feature flags (causes build conflicts). Bench iterations pass their own `--tmp-dir`, but still contend for the machine and the build. Always run sequentially.

## Scripts

Build and bench tooling is in `brokkr`, gate and devkit tooling in `crates/`; the scripts that matter are the
Node validation oracles below. (`scripts/ocean-coverage.sh` and the
`ocean-coverage` subcommand were deleted 2026-07-24: the verbatim baseline
they needed required `--no-ocean-simplify`, removed 2026-07-14, and the
diagnostic they drove - demoted from gate to triage after a confirmed
false negative - is covered baseline-free by `zoom-overlay.mjs`,
`svg-roi.mjs`, and tier-3 `regress --overlay`.)

**Node (`scripts/validate/`, pnpm; run from that directory):**
- `earcut-oracle.mjs <file.pmtiles> [layer|all] [threshold]` - **the MapLibre tessellation-fidelity gate.** Decodes every tile with @mapbox/vector-tile, groups rings with maplibre-gl's verbatim self-calibrating `classifyRings` (maxRings=500), tessellates each polygon with earcut, and reports per-zoom `earcut.deviation` plus misattached-hole counts (hole bbox outside its assigned outer). Pass = 0 over threshold, 0 misattached, on every polygon layer - which is what the `all` layer argument is for; a single-layer run covers only that layer. This is the oracle that caught the R23 ClosePath cursor bug after every internal validator passed for three months - run it on any change that touches geometry or MVT encoding.
- `feature-probe.mjs <file.pmtiles> <z> <x> <y> <layer> <featIdx>` - dumps one feature exactly as MapLibre sees it: per-ring vertex count, signed area, bbox, then classifyRings grouping and per-polygon deviation. For drilling into an oracle offender.
- `winding-probe.mjs <file.pmtiles> <z> <x> <y> [layer]` - per-ring signed-area/winding summary for every polygon feature in one tile.
- `layer-census.mjs <file.pmtiles> <z> <x> <y> [layer]` - lists every layer in one tile with feature count and geometry-type breakdown (plus a per-attribute value histogram for the named layer), consumer-path decode. For adjudicating "is this layer missing from the render or from the tile".
- `ring-cap-census.mjs <file.pmtiles> [layer|all]` - archive-wide rings-per-polygon census against MapLibre's 500-ring classifyRings clamp, which silently drops hole rings the earcut oracle then never sees. Gate: 0 polygons over the cap. Run on anything that consolidates features (the ocean union landing was the trigger; the three full-pass offenders at z9 and z10 were closed by the OCEAN_POLICY_VERSION v4 ring-cap partition, readings in reference/performance.md). `all` scans every polygon-carrying layer, printing one table per layer.
- `zoom-overlay.mjs <file.pmtiles> <z> <x> <y> <detailZ> [layer] [-o out.svg]` - low-zoom generalization adjudicator: one tile's polygons as fill with the same archive's detailZ geometry superimposed as a rescaled outline. A correct generalization tracks the outline within a few pixels evenhandedly; seam wedges, dropped fragments and spikes show as fill leaving the line locally. Render the same composite from a known-bad archive first to calibrate the eyeball.
- `ring-grouping-oracle.mjs <file.pmtiles> -o <out.txt>` - emits the canonical polygon ring grouping dump used to differentially inspect corpus rendering.
- `validate.mjs` / `roundtrip.mjs` - vtvalidate structural checks and decode/re-encode round-trip (NOTE: a round-trip through any single decoder cannot catch symmetric encoder/decoder convention bugs - that is what the earcut oracle is for).
- `boundary-line-oracle.mjs <file.pmtiles> [--only categories] [--census] [--min-extent N] [--strict]` - the `boundaries`-layer line-fidelity instrument. Decodes every line feature into its MoveTo-delimited sub-lines and counts, per zoom, palindromes (a sub-line equal to its own reverse), spurs (a retrace apex not at the sub-line ends, closure pair excluded for closed loops), intra-feature duplicates, and cross-feature duplicates (exact and reversed) - the last catches the maritime=true/false double-draw that `merge_same_attr_geometries` cannot merge across differing attributes. Only the two duplicate categories gate (exit 1): they read 0 on correct output. Palindrome and spur are ADVISORY: as output shapes they cannot separate a fabricated out-and-back from real geometry that quantization made degenerate, and denmark carries hundreds of those on correct output (2026-09-30 recalibration, reference/performance.md). The merger defects they were built for are gated in code by the witness-based invariant checker in `crates/lib/src/geometry/line_merge.rs`. `--census` adds a per-zoom histogram of retrace extent, `--min-extent N` names only offenders at least N units long, `--strict` gates every category. Run on any change touching boundary-line emission, the line merger, or closed-line simplification.
- `line-probe.mjs <file.pmtiles> <z> <x> <y> <featIdx> <subIdx>` - dumps one `boundaries` sub-line exactly as MapLibre decodes it (per-vertex coordinates) plus any spur apexes, for drilling into a boundary-line-oracle offender.
- `seam-probe.mjs <file.pmtiles> <z> <x> <y> [layer|all] [tolPx]` - cross-ring shared-edge adjudicator for polygon layers, consumer-path decode: classifies segment pairs from different rings as exact (bit-identical shared chain - the pinned-DP guarantee holding on the wire) or near-miss (nearly coincident but diverging - the seam signature). ADVISORY, not a gate: the near-miss count is a continuous measure that cannot separate close geography from a seam without source knowledge, so it names drill-down coordinates for feature-probe/zoom-overlay rather than rendering verdicts. Written for shared-edge seam analysis; use feature-probe/zoom-overlay for drill-down.
- `line-hausdorff.mjs <a.pmtiles> <b.pmtiles> <zmax> <minx,miny,maxx,maxy>` - per zoom and line layer, over tiles whose bytes differ inside a normalized-Mercator bbox, the distance from each side's in-tile vertices to the other side's nearest line SEGMENT (regress's displacement is vertex-to-vertex, so removing one interior vertex can read as thousands of units). ADVISORY, uncalibrated. Written for the 2026-11-15 per-zoom line simplification landing, where changed ferries, water_lines and land lines stayed within one tolerance (16 units) and the outliers were dropped sub-pixel features plus tiny loops in the tile buffer.
- `svg-roi.mjs <minx> <miny> <maxx> <maxy> <file.svg...>` - prints every path edge touching a bbox ROI in SVG dumps made with `brokkr run elivagar -- svg <path> ... -o`, so one defect region can be compared across many archives without reading whole tiles (no deps, plain node). Built for the 2026-07-15 stale-ocean-artifact hunt; the archive-bracketing idiom is: dump the same tile from each archive, scan the same ROI, diff the edges.
- `overlay-diff.mjs [--rings] <overlay.svg...>` - summarizes `regress --overlay` SVGs (`brokkr run elivagar-corpus -- regress ... --overlay`): per changed feature pair, the vertices and edges present on only one side, and how many differing edges touch the visible tile square [0, 4096]^2 (no deps, plain node). ADVISORY: 0 touching edges proves a change cannot alter what a tile-clipping fill renderer draws, but says nothing about strokes, translated layers or consumers that draw the buffer. Calibrated both ways on a synthetic pair; written for the 2026-09-30 OCEAN_POLICY_VERSION v5 adjudication, where every changed edge in 40 tiles sat in the right-hand buffer.

- `overlay-rank.mjs <overlay-dir> [top]` / `overlay-rank.mjs --rings <overlay.svg> [pair]` - ranks every `regress --overlay` polygon pair by absolute fill-area change, so the head of the list is where a dropped fragment or wedge would show; `--rings` lists the rings on each side of one pair that have no near-identical counterpart (bbox within 2 units, area within 2%). ADVISORY: area ranks, it cannot clear - a long buffer edge whose endpoint moves one unit reads as thousands of square units, and a moved notch can keep area equal. No deps, plain node. Written for the 2026-11-17 i_overlay 9.2.0 snapping adjudication, where every appearing or vanishing ring sat at the 256-unit minimum polygon area.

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

Cargo workspace. `crates/lib` is the `elivagar` library crate; `crates/cli` is `elivagar-cli`, which owns the `elivagar` binary and the tests that drive it (cargo hands `CARGO_BIN_EXE_elivagar` only to the package that owns the bin). Module paths below are relative to `crates/lib/src/`. Public API is `elivagar::run(&TilegenConfig)` plus the decode/write surface the corpus gate in `crates/corpus` links (`archive`, `tile_detail`, `provenance`). CLI uses clap derive with subcommands (`run`, `ocean-build`, `inspect`, `verify`, `svg`, `diag`); corpus, regress and compare-tiles live in `crates/corpus` (`elivagar-corpus`), and the brokkr.toml-aware tilegen and ocean-build drivers in `crates/devkit` (`elivagar-devkit`).

### Modules

**Pipeline orchestrator:**
- `pipeline.rs` - PBF → ocean → sort → assemble → PMTiles

**Shortbread profile:**
- `shortbread/` - tag matching, layer definitions, 26 layers, one module per layer family. Every `kind` value is declared in a `wire_kinds!` enum (`LandKind`, `StreetClass`, `LinkClass` and the other families) owning its wire name and its sort-record dictionary id, computed at compile time; land and street kinds also own their paint rank, which the matchers and verify both read. Attribute keys are one typed schema (`attr_keys!`): each key's wire id, name and value type, with typed constructors so a wrong-typed value does not compile. Matching yields provisional `Hits`; `Hits::finish` applies the area rules (boundary label zoom and `way_area`) with a lazily measured area, and emission reads only the finished `LayerMatch`
- `shortbread_tests.rs` - spec test cases (65+), loaded via `#[path]` from shortbread/mod.rs
- `shortbread/pois.rs` - POI tag matching
- `wire_format.rs` - sort record binary serialization; the reader yields a borrowed `FeatureRecord` view that assembly pushes into the tile model

**Geometry + encoding:**
- `geometry/` - Mercator projection, line clipping, and Douglas-Peucker simplification helpers. Polygon clipping uses the shared integer geometry engine described below.
- `geometry/poly/` - shared integer polygon path, split by job: `space.rs` (quantize, rescale, tile arithmetic), `ring.rs` (hygiene, orientation, area, pin masks), `simplify.rs` (DP, VW, window thinning), `boolean.rs` (facade over `geometry/overlay/`), `clip_rect.rs` (fast rectangle clipper), `encode.rs` (MVT polygon command encoding), `pyramid.rs` (descent, parallel split, ring-cap partition). It is the shared integer polygon path for ocean and OSM geometry: early quantization to max_zoom pixel space (MVT extent units, unclamped and antimeridian-safe), exact shift-round per-zoom rescale, rotation-invariant pin-aware integer DP, and Simplify/Intersect topology operations with NonZero fill through the in-tree `geometry/overlay/` engine (ported from i_overlay, which remains only a dev-dependency differential oracle). Root selection uses recursive buffered-range bisection (`root_bisect`, halving the longer axis, the successor to row-band bisection); buffered child-cell clipping drives descent. ALL polygon emission goes through this shared pyramid engine (`emit_shape_pyramid` and its cell entry point, with per-zoom fragment emission in `emit_cell`, replacing the old `emit_shape_for_zoom`; full fills use `emit_full_subtree`). Coordinate spaces and conversions are described in `reference/coordinates.md`.
  `geometry/poly/pyramid.rs` partitions any normalized shape carrying more than `mvt::MAX_FEATURE_RINGS` (500) contours by recursive bisection of its buffered tile rect, because MapLibre's classifyRings clamps EACH classified polygon at 500 rings and silently drops the rest. The halves share their integer cut coordinate so pieces abut exactly under nonzero fill. The ring-cap census and earcut oracle (scripts/validate/) are the geometry checks for polygon output; the earcut oracle is the standing gate with zero deviant polygons and zero misattached holes on every polygon layer for every build that touches geometry or MVT encoding.
- `mvt/` - MVT protobuf encoder. CRITICAL: ClosePath does NOT move the delta cursor (MVT spec 4.3.3.3) - a symmetric encoder/decoder violation of this was invisible to all internal round-trips for three months (ledger R23)
- `tile_model/` - the format-neutral tile model MVT and MLT both encode from: features, attribute interning, and the same-attribute and line merge passes (`tile_model/merge.rs`)
- `tile_model/commands.rs` - THE geometry command decoder: wire mechanics (command ids, truncation, zigzag, the ClosePath cursor rule) and the strict spec 4.3.4 grammar, implemented once. tile_detail, verify, svg, diag, the line merger, MLT and the tests all decode through it, each building its own output from its events. Do not add another command-stream decoder; one in-crate decoder still round-trips symmetrically with the encoder, so the earcut oracle stays the independent check
- `mvt/message.rs` - THE MVT protobuf message reader (tile, layer, feature, value envelopes) with the one error policy: read errors fail in both modes, `Strictness::Strict` rejects unknown and duplicate singular fields. tile_detail, verify (strict), svg and diag (tolerant) and the ocean artifact splice walk messages through it; do not hand-walk a tile with a protobuf cursor elsewhere. Ring grouping lives once too, `geometry::polygon::group_rings`, shared by tile_detail and MLT
- `multipolygon.rs` - relation ring assembly
- `ocean/` - ocean shapefile processing (quantize-early integer boolean clipping via the shared `geometry/poly` pyramid; no scanline fill, no point-in-polygon, no S-H, no LandMask). `ocean/policy.rs` holds `OCEAN_POLICY_VERSION` and the pyramid parameters ocean selects; `ocean/key.rs` the artifact identity types and their wire shapes; `ocean/shapefile.rs` the ESRI Polygon reader (index validation, mmap, staged record validation, ring roles), free of sort and pyramid deps; `ocean/emit.rs` one pass into sort chunks plus the ocean counters; `ocean/retention.rs` keeps the outgoing artifact one generation deep. `ocean_build` itself lives in `pipeline/ocean_build.rs`, since it drives assembly. `ocean/plan.rs` is the one owner of the pass structure: always two passes, z0-z7 on the z7 grid and z8-z14 on the z14 grid, with the full shapefile serving both when no simplified one is named; a run's zoom window only truncates emission. `ocean/band.rs` owns extract-versus-artifact tile ownership (`OceanBand`), read by the producer's traversal filter and by assembly's splice and run-copy ranges. `ocean/artifact.rs` admits the world artifact once at run entry and reads its directory only at assembly. The z0-z7 pass unions the pre-split source cells before descent (OCEAN_POLICY_VERSION v3) - per-cell descent rendered seam wedges and min-area-dropped half-peninsulas at low zoom. Since OCEAN_POLICY_VERSION v4, emission partitions any polygon over MapLibre's 500-ring classifyRings clamp (see the geometry engine line above)

**Infrastructure:**
- `sort.rs` - external sort partitioned by Hilbert tile-id range at write time (z7-calibrated partitions, `PARTITION_SPLIT_Z`; chunk files uncompressed by default, LZ4/Snappy via `--compress-sort-chunks`; per-partition k-way merge via binary heap, consumed lazily by the assemble partition readers)
- `tiling.rs` - the two zoom domains (profile top `MAX_ZOOM` = z14, archive ceiling z31), the validated `TileId`, and the only Hilbert and per-zoom id-range arithmetic
- `resources.rs` - budget types, defaults and minimums, thread splits and env knobs, resolved once per run into `Resources` (emitted as `res_*` sidecar counters)
- `archive/` - PMTiles v3: `header.rs` (the 127-byte header, decoded losslessly, and `TileDecoder`, the one MVT+gzip readability decision), `directory.rs` (directory codec; `TileRun`/`TileRuns`, the leaf sentinel never leaves the codec), `reader.rs` (`Archive`, the only reader: positional reads publicly, a crate-internal mmap for the ocean artifact; validates directory routing and section bounds), `writer.rs` (the writer)
- `inspect.rs` - PMTiles v3 archive inspector (header + metadata reader)
- `svg.rs` - single-tile SVG renderer (decodes MVT geometry from PMTiles, outputs SVG). Viewer-flavored and for the eyeball only - corpus tiles are adjudicated from the canonical renders `elivagar-corpus` commits, never from this output
- `tile_detail.rs` - wire-order MVT decoder for out-of-crate adjudication: structural detail, no canonicalization, no hashing, selectable unknown-field strictness (strict for the corpus gate, tolerant for cross-producer comparison). The one decode surface the corpus canonical hash consumes
- `node_index.rs` - node coordinate index (SortedNodeStore for sorted PBFs, flat mmap fallback)
- `way_index.rs` - flat mmap'd way geometry index

### Pipeline phases

Sequential, same PBF input:
- **phase12**: PBF read + OSM feature emission → partitioned sort chunks + checkpoint
- **ocean**: shapefile read + ocean feature emission → more sort chunks.
  When `--ocean` names the durable world-ocean artifact (built once per
  shapefile release by `elivagar ocean-build`), this phase computes only
  the boundary band near the extract bbox edge (empty at world bounds)
  and assemble merges the artifact as run copies for the interior. The
  artifact is used because it was named, never because it was found: it
  serves only the MVT+gzip z0-14 contract at a matching compression
  level, and naming it for any other run is an error, not a silent
  fallback to computed ocean. Artifact-served tiles differ benignly from
  extract-computed ones (descent seams depend on the piece clip extent;
  adjudicated equivalent in the viewer 2026-07-12) - so the committed corpus
  baseline is artifact-active (its contract records the artifact key), the gate
  machine must pass the same artifact, and rotating the artifact forces a corpus
  rotation: `corpus check` refuses on the key until the baseline is re-blessed
  with `--rotate`.
- **sort**: partition bookkeeping only (near-zero; the merge is deferred)
- **assemble**: streamed per-partition merge → MVT encode + gzip + PMTiles write (parallel partition readers; merge/decompress cost lands in `assemble_reader_ns`)

`--skip-to ocean` reuses PBF chunks from a previous full run.
`--skip-to sort` reuses all chunks (PBF + ocean).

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
`--assemble-budget`, `--dedup-cap`), formats (`--tile-format`,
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
`brokkr run --with elivagar elivagar-devkit -- tilegen --dataset denmark
--variant locations`, then `brokkr run elivagar-corpus -- check --dataset
denmark --variant locations`.
Exit 0 passes; exit 1 names changed tiles; exit 2 is a contract refusal,
never a verdict; exit 3 is baseline trouble (damaged or stale baseline),
never a verdict on the archive. An intended output change rotates the
baseline with `brokkr run elivagar-corpus -- bless --dataset denmark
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

Spelled `brokkr run elivagar-corpus -- regress ...`. This takes two explicit
archives, with no registry. It is the attribution
instrument (`--overlay` renders per-tile diff SVGs), not the standing gate; the
natural comparand source is
`data/tilegen/<dataset>-<variant>-<commit>.pmtiles`. What it
computes: a semantic diff of two PMTiles archives
(MVT + gzip only). Decodes every tile into a canonical form (layers sorted,
features sorted, merged-feature components sorted - erasing intra-layer
feature order, the one dimension the pipeline deliberately leaves
unconstrained across archives, and nothing else). Within-run record order is
total (chunk-independent sort + paint-order key, `crates/lib/src/sort.rs` +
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
- `ELIVAGAR_LAYER_STATS=1` - emits the per-layer per-zoom sort-stats firehose (`sort_layer_<name>_z<z>_records`/`_bytes`/`_fanout_p50`/`p95`/`p99`/`max`/`above_N`, ~800 counters). Off by default so `brokkr sidecar --counters` stays readable; the per-layer totals (`sort_layer_<name>_records`/`_bytes`) are always emitted. Emitted at end of run, so it never affects timing. Set it (it is inherited by the child through `brokkr`) for layer or fanout-cap analysis.
- Memory instrumentation (`3a729ab`) - always-on, not feature-gated. Emits per-phase peak RSS (`phase12_rss_kb`, `ocean_rss_kb`, `sort_rss_kb`, `assemble_rss_kb`), `sort_chunks`, and in-flight HWM counters (`max_way_inflight_bytes`, `max_rel_inflight_bytes`, `max_assemble_batch_bytes`). Overhead is negligible: 4 `/proc` reads total, per-block byte estimation, per-feature counter increment. Nothing in hot inner loops.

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
- Ocean shapefile not included - fetch with `brokkr run elivagar-datasets -- download-ocean`, pass via `--ocean` flag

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
