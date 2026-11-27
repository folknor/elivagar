#!/usr/bin/env node
// Usage: node tile-feature-diff.mjs <current.pmtiles> <comparand.pmtiles>
//          [--point-min N] [--labels] [--quiet-polygons]
//          [--skip-layer NAME] [--tile z/x/y] [--dump]
//
// ADVISORY, uncalibrated. Feature-level diff of two archives, written for
// adjudicating an intended output change by hand. It walks both PMTiles
// directories, pairs every addressed tile, byte-compares each distinct
// payload pair once, and decodes the pairs that differ with
// @mapbox/vector-tile as MapLibre does.
//
// A differing tile is classed per layer:
//   order-only  equal once every polygon ring is rotated to its least
//               vertex and rings, parts and features are sorted
//   changed     anything else; each changed feature prints one line
//
// Polygon lines give the net signed area and ring count on each side and
// the count and bbox of vertices present on one side only. Point lines
// give the displacement in tile units; --point-min N hides moves below N
// (default 2) and a histogram always prints. --tile limits the run to one
// address and --dump prints that tile's changed features in full.
// --labels adds, under each listed point move, the smallest polygon ring
// containing the point on each side and where the point sits in that
// ring's bbox height, which tells a tie between symmetric scan lines from
// a changed host. --quiet-polygons drops the matched polygon lines and
// --skip-layer NAME (repeatable) counts a layer's changes without listing
// them.
//
// Feature ids are osm_id * 10 + type (1 node, 2 way, 3 relation).
import fs from 'node:fs';
import zlib from 'node:zlib';
import { PMTiles, tileIdToZxy } from 'pmtiles';
import { VectorTile } from '@mapbox/vector-tile';
import { PbfReader } from 'pbf';

const args = process.argv.slice(2);
const files = [];
let pointMin = 2;
let onlyTile = null;
let dump = false;
let labels = false;
let quietPolygons = false;
const skipLayers = new Set();
for (let i = 0; i < args.length; i++) {
  if (args[i] === '--point-min') pointMin = Number(args[++i]);
  else if (args[i] === '--tile') onlyTile = args[++i];
  else if (args[i] === '--dump') dump = true;
  else if (args[i] === '--labels') labels = true;
  else if (args[i] === '--quiet-polygons') quietPolygons = true;
  else if (args[i] === '--skip-layer') skipLayers.add(args[++i]);
  else files.push(args[i]);
}
if (files.length !== 2) {
  console.error('usage: tile-feature-diff.mjs <current.pmtiles> <comparand.pmtiles> [--point-min N] [--tile z/x/y] [--dump]');
  process.exit(2);
}

class FileSource {
  constructor(p) { this.fd = fs.openSync(p, 'r'); this.p = p; }
  getKey() { return this.p; }
  async getBytes(offset, length) {
    const buf = Buffer.alloc(length);
    fs.readSync(this.fd, buf, 0, length, offset);
    return { data: buf.buffer.slice(buf.byteOffset, buf.byteOffset + length) };
  }
  read(offset, length) {
    const buf = Buffer.alloc(length);
    fs.readSync(this.fd, buf, 0, length, offset);
    return buf;
  }
}

async function runs(file) {
  const source = new FileSource(file);
  const pm = new PMTiles(source);
  const header = await pm.getHeader();
  const out = new Map();
  const walk = async (offset, length) => {
    const entries = await pm.cache.getDirectory(source, offset, length, header);
    for (const e of entries) {
      if (e.runLength === 0) {
        await walk(header.leafDirectoryOffset + e.offset, e.length);
      } else {
        for (let k = 0; k < e.runLength; k++) out.set(e.tileId + k, e);
      }
    }
  };
  await walk(header.rootDirectoryOffset, header.rootDirectoryLength);
  return { source, header, out };
}

function decode(source, header, entry) {
  const raw = source.read(header.tileDataOffset + entry.offset, entry.length);
  const data = raw[0] === 0x1f && raw[1] === 0x8b ? zlib.gunzipSync(raw) : raw;
  return new VectorTile(new PbfReader(data));
}

function signedArea(ring) {
  let s = 0;
  for (let i = 0; i < ring.length; i++) {
    const a = ring[i];
    const b = ring[(i + 1) % ring.length];
    s += a.x * b.y - b.x * a.y;
  }
  return s / 2;
}

function canonRing(ring) {
  // loadGeometry repeats the first point at the end of a closed ring.
  const pts = ring.slice();
  const first = pts[0];
  const last = pts[pts.length - 1];
  if (pts.length > 1 && first.x === last.x && first.y === last.y) pts.pop();
  let best = 0;
  for (let i = 1; i < pts.length; i++) {
    if (pts[i].x < pts[best].x || (pts[i].x === pts[best].x && pts[i].y < pts[best].y)) best = i;
  }
  return pts.slice(best).concat(pts.slice(0, best));
}

function feature(f) {
  const geom = f.loadGeometry();
  const attrs = JSON.stringify(Object.entries(f.properties).sort());
  let parts;
  if (f.type === 3) parts = geom.map(canonRing);
  else parts = geom.map((p) => p.slice());
  const strs = parts.map((p) => p.map((q) => `${q.x},${q.y}`).join(' ')).sort();
  const exact = geom.map((p) => p.map((q) => `${q.x},${q.y}`).join(' ')).join('|');
  return { id: f.id ?? null, type: f.type, attrs, parts, key: strs.join('|'), exact };
}

function layerFeatures(layer) {
  const out = [];
  if (!layer) return out;
  for (let i = 0; i < layer.length; i++) out.push(feature(layer.feature(i)));
  return out;
}

function bbox(parts) {
  let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
  for (const p of parts) for (const q of p) {
    if (q.x < x0) x0 = q.x;
    if (q.y < y0) y0 = q.y;
    if (q.x > x1) x1 = q.x;
    if (q.y > y1) y1 = q.y;
  }
  return [x0, y0, x1, y1];
}

function overlap(a, b) {
  const w = Math.min(a[2], b[2]) - Math.max(a[0], b[0]);
  const h = Math.min(a[3], b[3]) - Math.max(a[1], b[1]);
  return w < 0 || h < 0 ? -1 : (w + 1) * (h + 1);
}

function vertexSet(parts) {
  const s = new Set();
  for (const p of parts) for (const q of p) s.add(`${q.x},${q.y}`);
  return s;
}

function onlyIn(a, b) {
  const sb = vertexSet(b);
  const pts = [];
  for (const p of a) for (const q of p) if (!sb.has(`${q.x},${q.y}`)) pts.push(q);
  if (pts.length === 0) return '0';
  const bb = bbox([pts]);
  return `${pts.length}@${bb[0]},${bb[1]}..${bb[2]},${bb[3]}`;
}

function describe(f) {
  if (!f) return 'absent';
  if (f.type === 3) {
    const area = f.parts.reduce((s, r) => s + signedArea(r), 0);
    const verts = f.parts.reduce((s, r) => s + r.length, 0);
    return `area=${area.toFixed(1)} rings=${f.parts.length} verts=${verts}`;
  }
  if (f.type === 1) return `pt=${f.parts.map((p) => `${p[0].x},${p[0].y}`).join(';')}`;
  return `lines=${f.parts.length}`;
}

function inRing(pt, ring) {
  let inside = false;
  for (let i = 0, j = ring.length - 1; i < ring.length; j = i++) {
    const a = ring[i];
    const b = ring[j];
    if ((a.y > pt.y) !== (b.y > pt.y) && pt.x < ((b.x - a.x) * (pt.y - a.y)) / (b.y - a.y) + a.x) inside = !inside;
  }
  return inside;
}

// The smallest ring of any polygon layer that contains the point, with the
// number of rings nested directly inside its bbox. Explains a label move:
// the scan lines of point-on-surface sit at fixed fractions of this ring's
// bbox height.
function hostRing(vt, pt) {
  let best = null;
  const all = [];
  for (const [name, layer] of Object.entries(vt.layers)) {
    for (let i = 0; i < layer.length; i++) {
      const f = layer.feature(i);
      if (f.type !== 3) continue;
      for (const ring of f.loadGeometry()) {
        const r = canonRing(ring);
        const a = Math.abs(signedArea(r));
        all.push({ r, a, name });
        if (inRing(pt, r) && (!best || a < best.a)) best = { r, a, name };
      }
    }
  }
  if (!best) return null;
  const bb = bbox([best.r]);
  const holes = all.filter((o) => o.name === best.name && o.a < best.a && o.r.every((q) => q.x >= bb[0] && q.x <= bb[2] && q.y >= bb[1] && q.y <= bb[3]) && inRing(o.r[0], best.r) ).length;
  const clipped = bb[0] <= -64 || bb[1] <= -64 || bb[2] >= 4160 || bb[3] >= 4160;
  return { bb, a: best.a, name: best.name, n: best.r.length, holes, clipped };
}

function labelNote(va, vb, pc, pb) {
  const hc = hostRing(va, pc);
  const hb = hostRing(vb, pb);
  const show = (h, pt) => {
    if (!h) return 'no-host';
    const f = (pt.y - h.bb[1]) / (h.bb[3] - h.bb[1]);
    return `${h.name} bbox=${h.bb} n=${h.n} inside=${h.holes}${h.clipped ? ' CLIPPED' : ''} f=${f.toFixed(3)}`;
  };
  let verdict = 'other';
  if (hc && hb) {
    const same = hc.bb.every((v, i) => Math.abs(v - hb.bb[i]) <= 1);
    const fc = (pc.y - hc.bb[1]) / (hc.bb[3] - hc.bb[1]);
    const fb = (pb.y - hb.bb[1]) / (hb.bb[3] - hb.bb[1]);
    if (!same) verdict = 'host-ring-differs';
    else if (Math.abs(fc + fb - 1) < 0.03) verdict = 'same-host symmetric-flip';
    else if (Math.abs(fc - fb) < 0.02) verdict = 'same-host same-line';
    else verdict = 'same-host other-line';
    if (same && hc.holes !== hb.holes) verdict += ' inside-count-differs';
  }
  return `    ${verdict}\n      cmp ${show(hb, pb)}\n      cur ${show(hc, pc)}`;
}

function kind(attrs) {
  const m = attrs.match(/\["kind","([^"]*)"\]/);
  return m ? m[1] : '';
}

const cur = await runs(files[0]);
const cmp = await runs(files[1]);

const pairs = new Map();
let onlyCur = 0;
let onlyCmp = 0;
for (const [tileId, e] of cur.out) {
  const o = cmp.out.get(tileId);
  if (!o) { onlyCur++; continue; }
  const key = `${e.offset}:${o.offset}`;
  const p = pairs.get(key);
  if (p) p.count++;
  else pairs.set(key, { a: e, b: o, tileId, count: 1 });
}
for (const tileId of cmp.out.keys()) if (!cur.out.has(tileId)) onlyCmp++;

const summary = new Map();
const bump = (k, n = 1) => summary.set(k, (summary.get(k) ?? 0) + n);
const lines = [];
const pointMoves = new Map();
let differingPairs = 0;
let differingTiles = 0;

for (const p of pairs.values()) {
  const [z, x, y] = tileIdToZxy(p.tileId);
  if (onlyTile && onlyTile !== `${z}/${x}/${y}`) continue;
  const ra = cur.source.read(cur.header.tileDataOffset + p.a.offset, p.a.length);
  const rb = cmp.source.read(cmp.header.tileDataOffset + p.b.offset, p.b.length);
  if (ra.equals(rb)) continue;
  differingPairs++;
  differingTiles += p.count;
  const va = decode(cur.source, cur.header, p.a);
  const vb = decode(cmp.source, cmp.header, p.b);
  const names = new Set([...Object.keys(va.layers), ...Object.keys(vb.layers)]);
  let tileChanged = false;
  let tileOrder = false;
  let tileExact = false;
  for (const name of names) {
    const fa = layerFeatures(va.layers[name]);
    const fb = layerFeatures(vb.layers[name]);
    const tag = (f) => `${f.id}#${f.type}#${f.attrs}#${f.key}`;
    const exactA = fa.map((f) => `${f.id}#${f.type}#${f.attrs}#${f.exact}`);
    const exactB = fb.map((f) => `${f.id}#${f.type}#${f.attrs}#${f.exact}`);
    if (exactA.length === exactB.length && exactA.every((s, i) => s === exactB[i])) continue;
    const bag = new Map();
    for (const f of fb) {
      const t = tag(f);
      const list = bag.get(t);
      if (list) list.push(f); else bag.set(t, [f]);
    }
    const restA = [];
    for (const f of fa) {
      const list = bag.get(tag(f));
      if (list && list.length) list.pop(); else restA.push(f);
    }
    const restB = [...bag.values()].flat();
    if (restA.length === 0 && restB.length === 0) {
      const sortedEqual = exactA.slice().sort().join('\n') === exactB.slice().sort().join('\n');
      if (sortedEqual) { bump(`z${z} ${name} feature-order-only`); tileExact = true; }
      else { bump(`z${z} ${name} order-only`); tileOrder = true; }
      continue;
    }
    tileChanged = true;
    // Pair what is left: same id and type first, then same attributes by bbox.
    const used = new Set();
    const pairsOut = [];
    for (const f of restA) {
      let best = -1;
      let bestScore = -2;
      const fbb = bbox(f.parts);
      for (let i = 0; i < restB.length; i++) {
        if (used.has(i)) continue;
        const g = restB[i];
        if (g.type !== f.type || g.id !== f.id) continue;
        if (f.id === null && g.attrs !== f.attrs) continue;
        const score = overlap(fbb, bbox(g.parts));
        if (score > bestScore) { bestScore = score; best = i; }
      }
      if (best >= 0 && (f.id !== null || bestScore >= 0)) { used.add(best); pairsOut.push([f, restB[best]]); }
      else pairsOut.push([f, null]);
    }
    restB.forEach((g, i) => { if (!used.has(i)) pairsOut.push([null, g]); });
    for (const [f, g] of pairsOut) {
      const ref = f ?? g;
      if (skipLayers.has(name)) {
        bump(`z${z} ${name} changed (lines skipped)`);
        continue;
      }
      const where = `z${z}/${x}/${y} ${name} ${ref.id ?? 'anon'} ${kind(ref.attrs)}`;
      if (f && g && f.type === 1) {
        const d = Math.max(Math.abs(f.parts[0][0].x - g.parts[0][0].x), Math.abs(f.parts[0][0].y - g.parts[0][0].y));
        const attr = f.attrs === g.attrs ? '' : ' ATTRS';
        bump(`z${z} ${name} point-moved${attr}`);
        const bucket = d === 0 ? '0' : d <= 1 ? '1' : d <= 4 ? '2-4' : d <= 16 ? '5-16' : d <= 64 ? '17-64' : '65+';
        pointMoves.set(`${name} ${bucket}`, (pointMoves.get(`${name} ${bucket}`) ?? 0) + 1);
        if (d >= pointMin || attr) {
          lines.push(`${where} moved=${d} ${describe(g)} -> ${describe(f)}${attr}`);
          if (attr && !labels) lines.push(`    cur ${f.attrs}\n    cmp ${g.attrs}`);
          if (labels && d >= pointMin) {
            const note = labelNote(va, vb, f.parts[0][0], g.parts[0][0]);
            lines.push(note);
            bump(`LABEL ${note.split('\n')[0].trim()}`);
          }
        }
        continue;
      }
      if (f && g) {
        const attr = f.attrs === g.attrs ? '' : ' ATTRS';
        bump(`z${z} ${name} geometry-changed${attr}`);
        if (!quietPolygons) lines.push(`${where} cmp[${describe(g)}] cur[${describe(f)}] only_cmp=${onlyIn(g.parts, f.parts)} only_cur=${onlyIn(f.parts, g.parts)}${attr}`);
        if (attr) lines.push(`    cur ${f.attrs}\n    cmp ${g.attrs}`);
      } else if (f) {
        bump(`z${z} ${name} added`);
        lines.push(`${where} ADDED cur[${describe(f)}] bbox=${bbox(f.parts)}`);
      } else {
        bump(`z${z} ${name} missing`);
        lines.push(`${where} MISSING cmp[${describe(g)}] bbox=${bbox(g.parts)}`);
      }
      if (dump) {
        for (const [label, h] of [['cur', f], ['cmp', g]]) {
          if (!h) continue;
          lines.push(`    ${label} ${h.attrs}`);
          for (const part of h.parts) {
            lines.push(`      ${h.type === 3 ? `a=${signedArea(part).toFixed(1)} ` : ''}${part.map((q) => `${q.x},${q.y}`).join(' ')}`);
          }
        }
      }
    }
  }
  if (tileChanged) bump('TILES changed', p.count);
  else if (tileOrder) bump('TILES order-only (ring start, ring order)', p.count);
  else if (tileExact) bump('TILES feature-order-only', p.count);
  else bump('TILES byte-different, decoded-equal', p.count);
}

console.log(`addressed: current ${cur.out.size} comparand ${cmp.out.size} only_current ${onlyCur} only_comparand ${onlyCmp}`);
console.log(`differing payload pairs ${differingPairs}, tiles ${differingTiles}`);
for (const [k, v] of [...summary].sort()) console.log(`${String(v).padStart(7)}  ${k}`);
console.log('point displacement histogram (tile units):');
for (const [k, v] of [...pointMoves].sort()) console.log(`${String(v).padStart(7)}  ${k}`);
console.log('changed features:');
for (const l of lines) console.log(l);
