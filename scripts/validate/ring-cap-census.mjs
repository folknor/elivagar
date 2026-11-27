// Rings-per-polygon census against MapLibre's EARCUT_MAX_RINGS=500 clamp.
// Usage: node ring-cap-census.mjs <file.pmtiles> [layer|all] [--unique]
//
// MapLibre's classifyRings silently drops excess holes when a polygon
// crosses the cap, and the earcut oracle checks only the rings it retains.
// This census follows the same winding-based grouping with no clamp.
// Run it on changes that consolidate features. Pass requires 0 polygons
// over 500 rings. Any over-cap polygon exits 1. A missing path exits 2.
//
// The default layer is ocean. Use all to scan every polygon-carrying
// layer. With --unique, each payload (offset and length) counts only at
// its first encountered tile. The scan skips payloads that fail gzip
// decompression. Each layer gets a table of per-zoom polygon counts,
// maximum rings and location, and over-cap counts. The report lists the
// total number of offenders and names the first 50 if any exceed the cap.
// The per-layer tables use the same format in single-layer and all scans.
//
// Built for the low-zoom ocean union (OCEAN_POLICY_VERSION v3), which
// consolidated thousands of per-cell features into a few shapes with many
// holes. The census found three offenders at z9 and z10 in the full ocean
// pass. The v4 ring-cap partition cleared the rebuilt Denmark archive and
// world artifact. See the before/after readings in reference/performance.md.
import { readFileSync } from "node:fs";
import { PMTiles, tileIdToZxy } from "pmtiles";
import { VectorTile } from "@mapbox/vector-tile";
import { PbfReader } from "pbf";
import { gunzipSync } from "node:zlib";

const args = process.argv.slice(2);
const unique = args.includes("--unique");
const positional = args.filter(arg => arg !== "--unique");
const [path, layerName = "ocean"] = positional;
if (!path) {
  console.error("usage: node ring-cap-census.mjs <file.pmtiles> [layer|all] [--unique]");
  process.exit(2);
}
const allLayers = layerName === "all";
const CAP = 500;

class BufferSource {
  constructor(buf) { this.buf = buf; }
  getKey() { return "mem"; }
  async getBytes(offset, length) {
    return { data: this.buf.buffer.slice(this.buf.byteOffset + offset, this.buf.byteOffset + offset + length) };
  }
}

const buf = readFileSync(path);
const pm = new PMTiles(new BufferSource(buf));
const header = await pm.getHeader();

async function* allTiles() {
  const root = await pm.cache.getDirectory(pm.source, header.rootDirectoryOffset, header.rootDirectoryLength, header);
  const stack = [root];
  while (stack.length) {
    const dir = stack.pop();
    for (const entry of dir) {
      if (entry.runLength === 0) {
        const leaf = await pm.cache.getDirectory(pm.source, header.leafDirectoryOffset + entry.offset, entry.length, header);
        stack.push(leaf);
      } else {
        for (let i = 0; i < entry.runLength; i++) {
          yield { tileId: entry.tileId + i, offset: entry.offset, length: entry.length };
        }
      }
    }
  }
}

// VERBATIM maplibre-gl calculateSignedArea (p1 = current, p2 = PREVIOUS)
function calculateSignedArea(ring) {
  let sum = 0;
  for (let i = 0, len = ring.length, j = len - 1, p1, p2; i < len; j = i++) {
    p1 = ring[i];
    p2 = ring[j];
    sum += (p2.x - p1.x) * (p1.y + p2.y);
  }
  return sum;
}

// classifyRings grouping, verbatim except the clamp: we need true ring counts.
function groupRingCounts(rings) {
  if (rings.length <= 1) return [rings.length];
  const counts = [];
  let count = 0;
  let ccw;
  for (const ring of rings) {
    const area = calculateSignedArea(ring);
    if (area === 0) continue;
    if (ccw === undefined) ccw = area < 0;
    if (ccw === area < 0) {
      if (count > 0) counts.push(count);
      count = 1;
    } else {
      count++;
    }
  }
  if (count > 0) counts.push(count);
  return counts;
}

// layer name -> zoom -> stat. A single-layer run fills exactly one entry.
const perLayer = new Map();
const offenders = [];
let checked = 0;
const seenPayloads = new Set();

function zoomStat(name, z) {
  let perZoom = perLayer.get(name);
  if (!perZoom) {
    perZoom = new Map();
    perLayer.set(name, perZoom);
  }
  let stat = perZoom.get(z);
  if (!stat) {
    stat = { polygons: 0, maxRings: 0, maxAt: "", over: 0 };
    perZoom.set(z, stat);
  }
  return stat;
}

for await (const t of allTiles()) {
  const payloadKey = `${t.offset}:${t.length}`;
  if (unique && seenPayloads.has(payloadKey)) continue;
  if (unique) seenPayloads.add(payloadKey);
  const [z, x, y] = tileIdToZxy(t.tileId);
  const raw = buf.subarray(header.tileDataOffset + t.offset, header.tileDataOffset + t.offset + t.length);
  let data;
  try {
    data = raw[0] === 0x1f && raw[1] === 0x8b ? gunzipSync(raw) : raw;
  } catch {
    continue;
  }
  checked++;
  const vt = new VectorTile(new PbfReader(data));
  const names = allLayers ? Object.keys(vt.layers) : [layerName];
  for (const name of names) {
    const layer = vt.layers[name];
    if (!layer) continue;
    for (let i = 0; i < layer.length; i++) {
      const feature = layer.feature(i);
      if (feature.type !== 3) continue;
      const stat = zoomStat(name, z);
      for (const rings of groupRingCounts(feature.loadGeometry())) {
        stat.polygons++;
        if (rings > stat.maxRings) {
          stat.maxRings = rings;
          stat.maxAt = `z${z}/${x}/${y} feat ${i}`;
        }
        if (rings > CAP) {
          stat.over++;
          offenders.push(
            allLayers
              ? `${name} z${z}/${x}/${y} feat ${i}: ${rings} rings`
              : `z${z}/${x}/${y} feat ${i}: ${rings} rings`,
          );
        }
      }
    }
  }
}

let firstBlock = true;
for (const name of [...perLayer.keys()].sort()) {
  const perZoom = perLayer.get(name);
  if (!firstBlock) console.log("");
  firstBlock = false;
  console.log(`${path}  layer=${name}  cap=${CAP}  tiles=${checked}`);
  console.log("zoom  polygons  max_rings  over_cap  max_at");
  for (const z of [...perZoom.keys()].sort((a, b) => a - b)) {
    const s = perZoom.get(z);
    console.log(
      String(z).padStart(4),
      String(s.polygons).padStart(9),
      String(s.maxRings).padStart(10),
      String(s.over).padStart(9),
      ` ${s.maxAt}`,
    );
  }
}
if (!perLayer.size) {
  console.log(`${path}  layer=${layerName}  cap=${CAP}  tiles=${checked}`);
  console.log("zoom  polygons  max_rings  over_cap  max_at");
}
if (offenders.length) {
  console.log(`\n${offenders.length} polygons over the ${CAP}-ring MapLibre clamp:`);
  for (const line of offenders.slice(0, 50)) console.log(" ", line);
  process.exit(1);
}
console.log("\nNo polygon exceeds the MapLibre ring clamp.");
