#!/usr/bin/env node
// ADVISORY area ranking for corpus `regress --overlay` SVGs. No dependencies.
// Usage: node overlay-rank.mjs <overlay-dir> [top]
//        node overlay-rank.mjs --rings <overlay.svg> [pair]
//
// For each structural_moved polygon pair (current pink, comparand blue),
// sum the signed ring areas per side and take the absolute value. Print
// the top pairs (default 30) by absolute change, with the change relative
// to comparand area and the file and pair index. Finish with a count of
// pairs whose change is at most 16 square units. Inspect the largest
// changes for dropped fragments, wedges, or spikes. A one-unit move on a
// long buffer edge can change area by thousands of square units, and a
// moved notch can leave area equal.
//
// --rings prints area, vertex count, and bbox for each ring with no close
// counterpart. This mode indexes polygon paths only (zero-based, default
// 0), so its index can differ from the ranking on an SVG with lines. A
// counterpart has each bbox side within 2 units and absolute area difference
// at most the larger of 8 square units or 2% of the larger ring's area.
//
// Built for the 2026-11-17 i_overlay 9.2.0 snapping adjudication. Every
// appearing or vanishing ring was at the 256-square-unit minimum area.

import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';

const CURRENT = '#e91e63';
const COMPARAND = '#2196f3';

function parseRings(d) {
  const rings = [];
  let ring = null;
  for (const token of d.match(/[MLZ]|-?\d+(?:\.\d+)?/g) ?? []) {
    if (token === 'M') {
      ring = [];
      rings.push(ring);
    } else if (token === 'Z' || token === 'L') {
      continue;
    } else {
      const last = ring[ring.length - 1];
      if (last && last.length === 1) last.push(Number(token));
      else ring.push([Number(token)]);
    }
  }
  return rings;
}

function area(rings) {
  let sum = 0;
  for (const ring of rings) {
    for (let i = 0; i < ring.length; i++) {
      const [x0, y0] = ring[i];
      const [x1, y1] = ring[(i + 1) % ring.length];
      sum += x0 * y1 - x1 * y0;
    }
  }
  return Math.abs(sum / 2);
}

function ringArea(ring) {
  return area([ring]);
}

function ringBox(ring) {
  const xs = ring.map((p) => p[0]);
  const ys = ring.map((p) => p[1]);
  return `x ${Math.min(...xs)}..${Math.max(...xs)} y ${Math.min(...ys)}..${Math.max(...ys)}`;
}

/// Rings on one side with no counterpart on the other: a counterpart has a
/// bounding box within 2 units on every side and an area within 2% (or 8
/// square units). Prints each unmatched ring's area, vertex count and box.
function ringDelta(file, pair) {
  const svg = readFileSync(file, 'utf8');
  const paths = [
    ...svg.matchAll(/<path data-class="structural_moved" d="([^"]*)" fill="([^"]*)"/g),
  ].map((m) => ({ d: m[1], colour: m[2] }));
  const side = (c) => parseRings(paths.filter((p) => p.colour === c)[pair]?.d ?? '');
  const box = (r) => [
    Math.min(...r.map((p) => p[0])),
    Math.min(...r.map((p) => p[1])),
    Math.max(...r.map((p) => p[0])),
    Math.max(...r.map((p) => p[1])),
  ];
  const matches = (r, s) => {
    const a = box(r);
    const b = box(s);
    if (a.some((v, i) => Math.abs(v - b[i]) > 2)) return false;
    const x = ringArea(r);
    const y = ringArea(s);
    return Math.abs(x - y) <= Math.max(8, 0.02 * Math.max(x, y));
  };
  const cur = side(CURRENT);
  const cmp = side(COMPARAND);
  for (const [label, a, b] of [
    ['current', cur, cmp],
    ['comparand', cmp, cur],
  ]) {
    const unmatched = a.filter((r) => !b.some((s) => matches(r, s)));
    console.log(`${label}: ${a.length} rings, ${unmatched.length} unmatched`);
    for (const r of unmatched) {
      console.log(`  area ${ringArea(r).toFixed(1)}  ${r.length}v  ${ringBox(r)}`);
    }
  }
}

if (process.argv[2] === '--rings') {
  ringDelta(process.argv[3], Number(process.argv[4] ?? 0));
  process.exit(0);
}

const [dir, topArg] = process.argv.slice(2);
const top = Number(topArg ?? 30);
const rows = [];
for (const name of readdirSync(dir).filter((n) => n.endsWith('.svg')).sort()) {
  const svg = readFileSync(join(dir, name), 'utf8');
  const paths = [
    ...svg.matchAll(/<path data-class="structural_moved" d="([^"]*)" fill="([^"]*)"(?: stroke="([^"]*)")?/g),
  ].map((m) => ({ d: m[1], colour: m[2] === 'none' ? m[3] : m[2], line: m[2] === 'none' }));
  const cur = paths.filter((p) => p.colour === CURRENT);
  const cmp = paths.filter((p) => p.colour === COMPARAND);
  for (let i = 0; i < Math.max(cur.length, cmp.length); i++) {
    if (cur[i]?.line || cmp[i]?.line) continue;
    const a = cur[i] ? area(parseRings(cur[i].d)) : 0;
    const b = cmp[i] ? area(parseRings(cmp[i].d)) : 0;
    rows.push({ name, pair: i, a, b, diff: Math.abs(a - b) });
  }
}
rows.sort((x, y) => y.diff - x.diff);
console.log(`pairs ranked: ${rows.length}`);
console.log('diff_area  rel       current_area  comparand_area  file pair');
for (const r of rows.slice(0, top)) {
  const rel = r.b > 0 ? (r.diff / r.b).toExponential(2) : 'inf';
  console.log(
    `${r.diff.toFixed(1).padStart(9)}  ${rel.padEnd(8)}  ${r.a.toFixed(1).padStart(12)}  ${r.b.toFixed(1).padStart(14)}  ${r.name} ${r.pair}`,
  );
}
const small = rows.filter((r) => r.diff <= 16).length;
console.log(`pairs with |area change| <= 16 square units: ${small} of ${rows.length}`);
