# Structural

Shape and placement findings from the 2026-10-28 design hunt: axes that
should be types, and the moves, splits and rewrites, each with the payoff a
hunter claimed for it. Type proposals that owned a duplicated decision lived
with that decision in the consolidations file, now drained and deleted.

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

---

# Tests and documentation

## STR-035 - Test layouts mirror history and module privacy, not the design

- `geometry_tests.rs` (loaded via `#[path]`) covers the float side;
  `bounds_boolean_skipped_when_bbox_contained` asserts an ocean property
  (`push_quantized_pieces` in ocean/emit.rs) from inside the polygon engine's
  tests. Proposed: tests per module named by property.
- `shortbread_tests.rs` (`#[path]` from `shortbread/mod.rs`) still mixes ad
  hoc cases, the now-strict spec harness and a dated "2026-03-03 audit" block
  (B1-B7); per-layer tests beside the layer table would read better.

Reported by every hunt.

## reference/performance.md cites a validator that is not in the repository

The ring-cap partition close ("The cut line is not a seam") rests its
adjudication on `scripts/validate/cut-seam-probe.mjs`, which sweeps the cut
line for path coverage. The file is not in `scripts/validate/` and has no
history in any branch, so the instrument behind that reading cannot be
rerun. Either recover and commit it or reword the paragraph to say the
probe was a throwaway.

## reference/technical-implementation-spec.md cites a missing notes file

Its prior-art clause names `notes/rendering-fix-log.md` as "the ledger of
every tried and rejected approach (R01-R20, S01-S09)". The file does not
exist (reference/rendering-postmortem.md says that ledger lives in git
history), and a durable document may not cite `notes/` at all. Point it at
the postmortem or at the git history instead.

## Validator and detector references in AGENTS.md and reference/corpus.md

- AGENTS.md "Scripts" omits `scripts/validate/line-edge-diff.mjs`, whose
  header declares it a GATE for line-merging changes.
- reference/corpus.md "Limitations" names "the recorded seam-gap
  candidate" as a baseline-free detector without saying what or where it
  is; the only record is the needle-detector candidate in
  notes/planet-30gb-roadmap.md, which nothing durable may cite. State the
  candidate inline or drop it.

---

# Follow-ups from relation assembly

- Record the refused-world-winding relation census on a planet build
  using `multipolygon_winding_relations`.
- Closed-line simplification still chooses its Mercator start with
  `least_rotation`. Raw input also pins its source start by design because
  block-local pins cannot see junctions outside their own block.
