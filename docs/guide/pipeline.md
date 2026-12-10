# The Pipeline

Four sequential phases over the same PBF input.

## phase12 - PBF read and feature emission

A single pass reads the PBF, resolves way and relation geometry, matches tags
against the Shortbread profile, and emits sort records into partitioned chunk
files.

Node coordinates come from one of three places. If the PBF declares
locations-on-ways, coordinates are already embedded in the ways and no node
index exists at all - this is the production shape. If the PBF is sorted by
type then ID, nodes go into a compact in-RAM store with FOR compression.
Without the sorted header flag, `--force-sorted` selects that compact store
and checks monotonic node IDs. Otherwise the flat memory-mapped fallback
requires `--allow-unsafe-flat-index` at every input size, because even small
extracts can have large, sparse node IDs.

This is the largest phase at every input size, and at planet scale it is about
60% of wall time.

Layers accepting multiple OSM element types use `osm_id * 10 + type_code`
for feature ids, following Planetiler: node = 1, way = 2, relation = 3.
Raw ids above 900,719,925,474,098 fail emission in these layers, keeping
their encoded ids exact in MapLibre's JavaScript numbers. Single-source
layers keep raw ids, and ocean ids retain their existing scheme. Tile-local
merging removes ids from merged features, so ids do not guarantee persistent
feature-state identity across tiles, zooms, or rebuilds. See
[Feature ids](../reference/metadata#feature-ids-and-polygon-label-points)
for the layer list and complete contract.

## ocean - coastline emission

Ocean geometry from the `--ocean` inputs, covered in
[Ocean Input](./ocean). With the world artifact named, this phase computes
only the boundary band near the extract's bbox edge; at world bounds the band
is empty and the phase costs nothing.

## sort - partition bookkeeping

Near-zero. The external sort is partitioned by Hilbert tile-id range at
*write* time, so this phase only finalizes bookkeeping; the actual k-way merge
is deferred into assemble and happens per partition, in parallel.

## assemble - encode and write

One worker per thread claims a partition at a time, merges its records tile
by tile, builds and compresses each tile itself, and hands small chunks of
finished tiles to the PMTiles writer under a byte-budgeted claim window.

Hot partitions split further: any partition over twice the split target breaks
into contiguous tile-range pieces with boundaries picked at byte quantiles
from the bucket directories every sort chunk carries, each its own worker
job. Without that, one dense metropolitan z14
block sits behind a single slot and starves the writer while the claim window
never binds. Because one worker both reads and encodes its job, pieces are kept
small.

## Resuming

```sh
elivagar run input.osm.pbf -o out.pmtiles --profile shortbread-1.0 --skip-to assemble
```

`--skip-to ocean` reuses the PBF chunks from a previous run, `--skip-to sort`
reuses PBF and ocean chunks, `--skip-to assemble` jumps straight to tile
assembly.

A resume validates the checkpoint's input identity, producer config (the
profile included, so name the one that built the chunks) and sort chunk
codec against the current run and refuses a mismatch, so `--skip-to`
cannot silently blend two contracts into one archive. The checkpoint's extent
includes inline coordinates from every way in locations mode, since untagged
nodes may be absent. This buffered extent also sets the archive header's WGS84
bounds and center; ocean artifacts retain world bounds.

The `--compress-sort-chunks` setting must match the run that wrote the chunks.
Resuming at `sort` or `assemble` also requires a valid completion record from
the completed ocean pass and final chunk flush, and its ocean identity must
match the run's, since those resumes reuse the ocean chunks. If it is missing,
invalid or names another ocean, resume at `ocean`, which rebuilds the ocean
from whatever ocean input the run names, or run a full tilegen. Checkpoints from an
earlier format version require a full tilegen. See the [CLI reference](../reference/cli) for
the complete resume contract.

## Memory

Working queues have explicit bounds. Indices remain proportional to the input
and use the storage shown below:

| Stock | Bound |
|---|---|
| Sort chunk buffer | `--sort-budget`, default 1G |
| In-flight way blocks | `--way-budget`, and a hard count ceiling of `max(threads, 8)` blocks |
| Relation blocks | capped, replays the recorded relation frames past it |
| Way index | memory-mapped, disk-backed |
| Encoded-but-unwritten tiles | the assemble claim window, default 2 GiB |
| Tile dedup map | capped at 1M entries |

The planet build peaked at 12.7 GB with 30.5 GiB available.

One lesson is embedded in that table. Every queue between a parallel producer
and an ordered consumer needs an explicit window or byte bound decided at
design time - an unbounded queue plus an ordered-or-slow consumer plus one
straggler is how memory ends up scaling with input after all. That pattern bit
this pipeline three times in a single day before the rule was written down.

A second one: warm scratch whose lifetime exceeds its work item ratchets to
the worst item it ever served, times the pool width. Scratch lives exactly as
long as its work item, and reuse beyond that has to prove its wall-time win
against the retention it buys.
