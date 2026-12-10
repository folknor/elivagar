# Elivagar

Shortbread vector tile generator: OSM PBF in, PMTiles v3 with 26 layers out.

## Rules

- No gremlins: em-dash, en-dash, smart quotes and the like.
- Don't remind the user of the rules. The user can exempt you from any rule.
- `docs/` is the published VitePress site, written for outside readers; it
  may say less than `reference/` but never contradicts it.
- `reference/` is durable and the single source of truth; code comments may
  cite it, and the site includes it verbatim.
- `research/` is gitignored host-local vendored source. `research/pbfhogg/`
  is our PBF reader and injection counterpart. The polygon topology engine's
  reference is the registry `i_overlay` (also the dev-dependency
  differential oracle) and its helper crates, at the versions `Cargo.lock`
  resolves; an optional `research/iOverlay/` checkout is not the reference.
  Competitors: `planetiler/`, `tilemaker/`, `tippecanoe/`, `stedsplakat/`.
- Writing a plan or spec: read `reference/technical-implementation-spec.md`
  first.

### Bash

- Never read or write `/tmp`; all data lives in the project.
- Never run raw `cargo`, `curl`, `pkill`; use `brokkr`.
- Never run a binary or a Node oracle directly, even where an allowlist
  permits it. Everything goes through `brokkr run` or `brokkr bench`, whose
  machine-wide lock keeps runs from competing with other projects' builds
  and benches. Programs are in `brokkr.d/programs.toml`; arguments follow the
  name verbatim, no `--`.
- `VAR=x brokkr ...` is blocked by the permission matcher; use
  `scripts/envrun.sh VAR=x brokkr ...`.
- Run elivagar processes one at a time (shared `data/tilegen_tmp/`,
  conflicting profile features).

## brokkr

```
brokkr check
brokkr env                      # datasets with computed XXH128 for brokkr.toml
brokkr results [UUID] [--compare A B] [--command C] [--param K=V]
               [--grep S] [--grep-v S] [--env K=V] [--top N]
brokkr sidecar <UUID> [--human] [--stalls] [--counters] [--markers]
               [--durations] [--samples ...] [--stat FIELD]
brokkr sidecar --compare A B
brokkr sidecar dirty
brokkr clean [--dry-run]        # brokkr's scratch and leases; ours: brokkr run clean
brokkr history [--failed] [--since D] [--slow MS] [-n N]
brokkr fmt
```

Dirty-tree runs are stored, marked `-dirty`, never compared (`.md` files and
root `brokkr.toml` don't count). `--compare` pairs only same-class runs
(timing, `--hotpath`, `--alloc`).

## Commands

```
# devkit (plain runs, nothing stored)
brokkr run tilegen [--dry-run] [--dataset D] [--variant V] [--tilegen BLOCK]
                   [--skip-to ocean|sort|assemble]
brokkr run ocean-build [--dry-run]
brokkr run archive [--dataset D] [--variant V] [--commit H | --file P]
brokkr run list [--dataset D] [--variant V]       # marks evict-next
brokkr run clean [--dry-run] [--archives [--keep N]]

# corpus (dir defaults to corpus/<dataset>, --variant to raw)
brokkr run corpus check|bless|render|render-manifest|rings|mutate
           [--dataset D] [--variant V] [--commit H | --file P] [--corpus DIR]
brokkr run corpus regress [--dataset D] [--variant V] [--commit H | --file P]
           (--against PATH | --against-commit H) [--against-variant V]
           [--raw-exact | --tol N --max-moved M] [--overlay] [--json]
brokkr run corpus stats [--dataset D] [--variant V] [--commit H | --file P]
brokkr run corpus compare-tiles A B [--sample N]

# the elivagar binary
brokkr run elivagar -- inspect|verify|diag|svg <path> [...]
brokkr run elivagar -- verify <path> [--unique-payloads] [--geometry-stats]
brokkr run elivagar -- svg <path> -z Z -x X -y Y [-W w] [-H h] [-l layers] [-o f]

# datasets and toolchains
brokkr run datasets download <region> [--no-derive]
brokkr run datasets register <dataset> <variant> <file>
brokkr run datasets download-ocean|download-natural-earth
brokkr run tools planetiler|tilemaker|ocean-4326

# measured runs: brokkr options, bench name, bench params
brokkr bench [--iterations N] [--hotpath | --alloc] [--commit REF] [--dry-run]
             tilegen|tilegen-mlt [--dataset D] [--variant V] [--tilegen BLOCK]
                     [--skip-to ...] [--stop MARKER] [--verbose yes]
brokkr bench [...] pmtiles-writer [--tiles N] [--runs N]
brokkr bench [...] node-store [--nodes M] [--ways K] [--random M] [--runs N]
brokkr bench [...] planetiler|tilemaker [--dataset D] [--variant V]
brokkr bench --test
```

- Archives are `data/tilegen/<dataset>-<variant>-<commit>.pmtiles`, named
  from the commit in the archive's own provenance, so `--with-commit` builds
  land under their own name. A dirty build lands in `<commit>+dirty`, never
  in the clean slot. Retention keeps 5 clean and 5 dirty per dataset and
  variant.
- Resolver `--commit` picks which archive to open, never what to build:
  `--commit H` is H's clean build, `H+dirty` its last dirty one, none the
  working tree as it is, so after an edit or a commit, rebuild before
  `corpus check`. A slot whose provenance is not the build it names is
  refused.
  `--file` is for non-dataset archives (the world ocean artifact).
- `--unique-payloads` is the only tractable way to verify the ocean artifact.
- `bless` is journaled; while `<corpus>/.bless-journal` exists, `check` and
  `render-manifest` exit 3 and the next `bless` replays it.
- Benches live in `brokkr.d/benches.toml` (header documents the rules) and
  `benches/`. Result is the fastest of `--iterations` (default 3).
  `--skip-to` costs an untimed setup run per iteration. `--stop` under a
  profile still yields the report (SIGTERM handler,
  `crates/cli/src/signals.rs`).
- planetiler and tilemaker need `brokkr run tools ...` first; the tilemaker
  build needs Boost filesystem and program_options, Lua 5.3, shapelib,
  sqlite3 and rapidjson dev packages.
- Devkit resolves hosts and paths by brokkr's rules, tested against brokkr's
  fixtures in `crates/devkit/tests/fixtures/brokkr-host/`.

### Tilegen config

`tilegen` has no pipeline flags. The profile (required), ocean inputs,
format, budgets and geometry live in `[<host>.tilegen.<block>]` in `brokkr.d/hosts/<host>.toml` (schema in
`crates/devkit/src/tilegen.rs`). To A/B a setting, add a block. Nothing is
inferred from the filesystem: an omittable flag is a hidden default, and
auto-detected ocean inputs once made two identical-looking runs differ.
The archive store holds `shortbread-1.0` builds only (slots carry no
profile); build 1.1 through `brokkr bench`.
`meta.*` kv pairs are for runtime observations only.

### Sidecar

Only `brokkr bench` children emit metrics. Phase markers are the four
`telemetry::Phase` values only; everything else is a counter, `*_wait_ns`
for stalls and `*_ns` for busy time. Reading the numbers:
`reference/performance.md`.

## Standing gate

```
brokkr run tilegen --dataset denmark --variant locations
brokkr run corpus check --dataset denmark --variant locations
```

Exit 0 pass, 1 changed tiles, 2 contract refusal, 3 baseline trouble; only
0 and 1 are verdicts. Intended output change: `brokkr run corpus bless
--dataset denmark --variant locations --rotate` in the landing commit,
reviewed on the corpus diff. A tolerance landing gates on `regress --tol N
--max-moved M` (`--max-moved` defaults to 0). Output-neutral check of two
archives: `regress --raw-exact`. Full methodology: `reference/corpus.md`.

- `regress` checks no contract. Comparing locations against raw yields a
  six-figure structural diff between two correct builds; check
  `inspect`'s provenance first. In provenance, `Input` + `Config` is the
  comparability contract; `Build`, `Effective`, `Resumed` are diagnostic and
  never equality-gated.
- Two builds of one commit are byte-identical, on any host: transcendentals
  go through `geometry/math.rs`, never the host libm. `regress`
  canonicalizes only intra-layer feature order, which different commits may
  legitimately change.
- `elivagar-corpus` is the sole reader and writer of the committed baseline
  (`corpus/`); the `elivagar` binary never reads it.

## Oracles

`scripts/validate/`, dependencies via pnpm from its own lockfile. Each
script's header is its manual.

```
# GATES
brokkr run earcut-oracle <file> all [threshold] [--unique]    # geometry or MVT changes
brokkr run ring-cap-census <file> [layer|all] [--unique]      # feature consolidation
brokkr run boundary-line-oracle <file> [--only C] [--census] [--min-extent N] [--strict]
brokkr run line-edge-diff <a> <b>                             # line merging
brokkr run ring-grouping-oracle <file> -o <out>               # must byte-match corpus rings
# ADVISORY
brokkr run feature-probe <file> z x y <layer> <featIdx>
brokkr run winding-probe <file> z x y [layer]
brokkr run layer-census <file> z x y [layer]
brokkr run zoom-overlay <file> z x y <detailZ> [layer] [-o out.svg]
brokkr run line-probe <file> z x y <featIdx> <subIdx>
brokkr run seam-probe <file> z x y [layer|all] [tolPx]
brokkr run line-hausdorff <a> <b> <zmax> <minx,miny,maxx,maxy>
brokkr run svg-roi <minx> <miny> <maxx> <maxy> <file.svg...>
brokkr run tile-feature-diff <current> <comparand> [--point-min N] [--labels]
           [--quiet-polygons] [--tile z/x/y] [--dump]
brokkr run overlay-diff [--rings] <overlay.svg...>
brokkr run overlay-rank <dir> [top] | --rings <overlay.svg> [pair]
brokkr run validate | roundtrip                               # roundtrip is broken
```

Gates pass at count 0. boundary-line gates only its duplicate categories;
palindromes and spurs are advisory.

A new oracle becomes a gate only once it (a) fires on a known-bad artifact,
(b) clears on a known-good one or a defect-free control region, and (c)
measures the defect itself, with the "what does a correct build score?"
arithmetic done before choosing a threshold. Gate categorical defects with
near-zero base rate, decoded the way MapLibre decodes. Never threshold a
continuous quantity that is legitimately large on good output: the deleted
ocean-coverage measure failed a correct ocean fix that way. The ocean gates
are the visual check and earcut.

## Architecture

Crates: `lib` (`elivagar`), `cli` (the `elivagar` binary), `corpus`,
`devkit`, `datasets`, `tools`.

Modules, relative to `crates/lib/src/`:

- `archive/` PMTiles v3 I/O
- `config.rs` generation config types
- `telemetry/` sidecar protocol, phase markers, counters, allocator snapshots
- `decode_error.rs` shared decode errors
- `diag.rs` tile diagnostics
- `emit.rs` feature-to-sort-record emission for ways and relations
- `geometry/` projection, clipping, simplification, polygon emission,
  tile-local geometry (`tile_geom.rs`)
- `geometry/multipolygon/` relation assembly, longitude lifting, parity fill,
  labels
- `inspect.rs` archive inspection
- `mlt.rs` MapLibre Tile encoding
- `mvt/` MVT encoding and message reading
- `node_index.rs` node coordinates
- `ocean/` ocean shapefiles and artifact
- `pipeline/` generation and ocean artifact orchestration
- `provenance.rs` build and input metadata
- `resources.rs` memory and concurrency budgets
- `shortbread/` schema and tag matching
- `sort/` external sort of feature records
- `svg.rs` SVG previews
- `test_support.rs` test helpers
- `tile_detail.rs` structural MVT decoding
- `tile_model/` layer model for assembly, shared MVT command decoder
- `tiling.rs` zoom ranges, Hilbert addressing
- `verify/` archive validation
- `way_index.rs` way geometry
- `wire_format.rs` sort record codec

Phases: **phase12** (read PBF, checkpoint feature chunks), **ocean**,
**sort**, **assemble** (merge, encode, write).

Cross-module rules:

- One MVT command decoder (`tile_model/commands.rs`), one message reader
  (`mvt/message.rs`). Never add another.
- All polygon emission goes through the `geometry/poly` pyramid.
- `ClosePath` leaves the delta cursor unchanged. Round trips can't catch a
  symmetric violation, so earcut gates every geometry or MVT change.
- Partition polygons over 500 rings (MapLibre's `classifyRings` clamp).
- The ocean artifact is used only when named; rotating it rotates the corpus.

## elivagar CLI

Complete surface: `reference/cli.md`. Either a setting is explicit or it is
not set.

`elivagar run <INPUT> -o <OUTPUT> --profile shortbread-1.0|shortbread-1.1
--ocean <SPEC>...`; `--profile` has no default, omit `--ocean` for no
ocean. Shapefile specs partition z0-z14 as `z0-z14:<shp>` or the
`z0-z7:`/`z8-z14:` pair, nothing else. The `.pmtiles` artifact is a cache
that needs the shapefiles beside it. Production:

```
--ocean z0-z7:data/simplified-water-polygons-split-3857/simplified_water_polygons.shp
--ocean z8-z14:data/water-polygons-split-3857/water_polygons.shp
--ocean data/ocean-tiles.pmtiles
```

`svg` fills nonzero, as MapLibre does. `diag` prints per-ring winding (CW
outer, CCW hole).

## Conventions

- System allocator, by measurement (`crates/cli/src/main.rs`); no allocator
  dependency without a fresh A/B.
- No `.unwrap()`; strict cast lints, annotate with `#[allow(clippy::cast_*)]`.
- Shortbread spec fixtures: `crates/lib/tests/fixtures/` (YAML).
- Test scratch comes from `brokkr-test-scratch` (git dev-dependency, pinned
  by rev): `crate::SCRATCH.dir(module_path!(), "test_name")` in the library,
  a `brokkr_test_scratch::declare!(SCRATCH, root = "../..")` per integration
  target. It lands in `.brokkr/test-scratch/`; `tempfile` is not a
  dependency. A (module, name) pair is claimable once per process, so a
  helper several tests share takes the caller's path.
- Test geometry must fit in one tile at the test zoom; a world-spanning
  polygon at z14 iterates 268M tiles and OOMs the machine.
- A knob is a flag or an env var, never both. Env vars (`capture_env` stores
  them with the run): `ELIVAGAR_ASSEMBLE_WORKERS`,
  `ELIVAGAR_ASSEMBLE_PARK_BUDGET`, `ELIVAGAR_ASSEMBLE_SPLIT_TARGET`,
  `ELIVAGAR_PHASE12_READ_SPILL_LANES` (spill helper cap during the read),
  `ELIVAGAR_REL_BLOCKS_CAP`, `ELIVAGAR_LAYER_STATS` (per-layer per-zoom sort
  counters; leave unset for timing).

## Benchmarks

Numbers, machines and reading discipline: `reference/performance.md`.
`brokkr bench` stores runs outside git in the configured results server or
the per-user `bench.db`. The tracked `.brokkr/results.db` holds legacy
typed-command history, and brokkr plans to retire its reader. Copy numbers
a spec cites into the spec or `reference/performance.md`.

```
brokkr bench tilegen --dataset denmark
brokkr results <uuid>
brokkr sidecar <uuid> --human
brokkr sidecar <uuid> --stalls --human
brokkr sidecar <uuid> --counters
brokkr bench --hotpath tilegen --dataset denmark
brokkr bench --alloc tilegen --dataset denmark
```

## Data

- `data/tilegen_tmp/` plain-run `--tmp-dir`, wiped every full run
- `data/scratch/` brokkr scratch; bench iterations get their own `--tmp-dir`
- Ocean shapefiles: `brokkr run datasets download-ocean`

## Document folders

| Folder | Holds | Rule |
|---|---|---|
| `reference/` | how it's built and why | durable, must be true, citable |
| `docs/` | how it's used | durable, must be true |
| `notes/` | todos, plans, research, bugs | transient, nothing durable cites it |
| `plans/` | retired | plans go in `notes/` |

Root convention files (`AGENTS.md`, `README.md`, `CHANGELOG.md`, ...) stay
at the root. Don't cite source line numbers in these folders.
