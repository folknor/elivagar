#!/usr/bin/env node
// Usage: node line-edge-diff.mjs <a.pmtiles> <b.pmtiles>
//
// GATE for changes to line merging. Compare undirected edge counts for
// every addressed tile, line layer and decoded attribute tuple. Below z14
// both inputs must have run the line merger. There the comparison uses
// sets because reverse-equivalent paths may be deduplicated.
//
// Calibration on Denmark locations, 2026-11-28:
// - Removing one edge and duplicating one edge in Theisvej at
//   14/8766/5130 each reported one changed group and exited 1.
// - Two independent builds of the typed geometry handoff agreed across
//   all 1,326,396 addressed tiles. Joined and split fixtures for one
//   z14 tile also agreed, preserving each edge's count.
// - Repartitioning and reversing paths leave the unordered edge set
//   invariant. At z14 the merger does not run, so the multiplicity of
//   each edge must also agree. The null result is zero changed groups.
import fs from 'node:fs';
import { gunzipSync } from 'node:zlib';
import { Compression, PMTiles, TileType, tileIdToZxy } from 'pmtiles';
import { VectorTile } from '@mapbox/vector-tile';
import { PbfReader } from 'pbf';

class FileSource {
  constructor(path) {
    this.path = path;
    this.fd = fs.openSync(path, 'r');
    this.size = fs.fstatSync(this.fd).size;
  }

  getKey() { return this.path; }

  async getBytes(offset, length) {
    // The PMTiles reader probes the first 16 KiB, even for tiny archives.
    const available = offset === 0 ? Math.min(length, this.size) : length;
    const data = new ArrayBuffer(available);
    const read = fs.readSync(this.fd, new Uint8Array(data), 0, available, offset);
    if (read !== available) throw new Error(`short read of ${this.path} at ${offset}`);
    return { data };
  }
}

async function* tileRuns(archive, source, header) {
  async function* visit(offset, length) {
    const entries = await archive.cache.getDirectory(source, offset, length, header);
    for (const entry of entries) {
      if (entry.runLength === 0) {
        yield* visit(header.leafDirectoryOffset + entry.offset, entry.length);
      } else {
        yield entry;
      }
    }
  }
  yield* visit(header.rootDirectoryOffset, header.rootDirectoryLength);
}

function edgeGroups(tile, useSet, compression) {
  const groups = new Map();
  if (!tile) return groups;
  const data = compression === Compression.Gzip ? gunzipSync(tile) : tile;
  const vector = new VectorTile(new PbfReader(data));
  for (const [name, layer] of Object.entries(vector.layers)) {
    for (let i = 0; i < layer.length; i++) {
      const feature = layer.feature(i);
      if (feature.type !== 2) continue;
      const tuple = Object.entries(feature.properties).sort().map(([attr, value]) => [
        attr,
        typeof value,
        typeof value === 'number' && Object.is(value, -0) ? '-0' : String(value),
      ]);
      const key = JSON.stringify([name, tuple]);
      if (!groups.has(key)) groups.set(key, new Map());
      const edges = groups.get(key);
      for (const path of feature.loadGeometry()) {
        for (let j = 1; j < path.length; j++) {
          const a = path[j - 1];
          const b = path[j];
          const aFirst = a.x < b.x || (a.x === b.x && a.y <= b.y);
          const [p, q] = aFirst ? [a, b] : [b, a];
          const edge = `${p.x},${p.y}:${q.x},${q.y}`;
          edges.set(edge, useSet ? 1 : (edges.get(edge) ?? 0) + 1);
        }
      }
    }
  }
  return groups;
}

function equalCounts(a, b) {
  if (!a || !b || a.size !== b.size) return false;
  for (const [edge, count] of a) if (b.get(edge) !== count) return false;
  return true;
}

const files = process.argv.slice(2);
if (files.length !== 2) {
  console.error('usage: line-edge-diff.mjs <a.pmtiles> <b.pmtiles>');
  process.exit(2);
}
const sources = files.map(file => new FileSource(file));
const archives = sources.map(source => new PMTiles(source));
const headers = await Promise.all(archives.map(archive => archive.getHeader()));
for (const header of headers) {
  if (header.tileType !== TileType.Mvt ||
      ![Compression.Gzip, Compression.None].includes(header.tileCompression)) {
    throw new Error("expected MVT tiles with gzip or no compression");
  }
}
const iterators = archives.map((archive, i) => tileRuns(archive, sources[i], headers[i]));
const cursors = await Promise.all(iterators.map(iterator => iterator.next()));
const nextIds = cursors.map(cursor => cursor.value?.tileId ?? Infinity);
const payloads = [undefined, undefined];
let tiles = 0;
let differences = 0;
try {
  while (!nextIds.every(id => id === Infinity)) {
    const id = Math.min(...nextIds);
    const coords = tileIdToZxy(id);
    const [z] = coords;
    // Compare one address unless both runs cover this address. Equal payload
    // pairs can settle the common range without visiting its other addresses.
    const active = nextIds.map(next => next === id);
    const ends = cursors.map(cursor => cursor.value ? cursor.value.tileId + cursor.value.runLength : Infinity);
    const stop = Math.min(...ends.map((end, i) => active[i] ? end : nextIds[i]));
    let span = stop - id;
    for (let i = 0; i < archives.length; i++) {
      if (!active[i] || payloads[i]) continue;
      const entry = cursors[i].value;
      const { data } = await sources[i].getBytes(headers[i].tileDataOffset + entry.offset, entry.length);
      payloads[i] = Buffer.from(data);
    }
    const results = payloads.map((payload, i) => active[i] ? payload : undefined);
    const equal = results[0] && results[1] &&
      headers[0].tileCompression === headers[1].tileCompression && results[0].equals(results[1]);
    // Differing blobs can span the zoom where multiplicity begins to count.
    if (!equal) span = 1;
    tiles += span;
    for (let i = 0; i < archives.length; i++) {
      if (!active[i]) continue;
      nextIds[i] += span;
      if (nextIds[i] === ends[i]) {
        cursors[i] = await iterators[i].next();
        nextIds[i] = cursors[i].value?.tileId ?? Infinity;
        payloads[i] = undefined;
      }
    }
    if (equal) continue;
    const [groupsA, groupsB] = results.map((tile, i) => edgeGroups(tile, z < 14, headers[i].tileCompression));
    for (const key of new Set([...groupsA.keys(), ...groupsB.keys()])) {
      if (equalCounts(groupsA.get(key), groupsB.get(key))) continue;
      console.log(`${coords.join('/')} ${key}`);
      differences++;
    }
  }
} finally {
  for (const source of sources) fs.closeSync(source.fd);
}
console.log(`${differences} differing line edge groups across ${tiles} addressed tiles`);
process.exitCode = differences === 0 ? 0 : 1;
