# Bugs

Defects the 2026-11-17 performance hunt turned up while reading the hot path.
Each is a hunter's source reading; none was reproduced. The fix pass should
expect some to be wrong. The raw reports are in the commit preceding the one
that added this file. Performance findings are in `notes/performance.md`.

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

# Ingest

## BUG-005 - pbfhogg's two element iterators visit plain and dense nodes in different orders

Reported by the shortbread-matching hunter. `for_each_element` visits plain
nodes before dense nodes within a group; `elements()` visits dense first
(`research/pbfhogg/src/read/block.rs`). Elivagar's node worker uses the former
and the sorted node store requires strictly increasing ids, so a group mixing
both representations behaves differently between the APIs. Blocks switching
to metadata-skipping iteration.

## BUG-006 - pbfhogg's geocode scanner misses duplicate string-table entries

Reported by the shortbread-matching hunter; in pbfhogg, not elivagar.
`resolve_tag_indices` (`research/pbfhogg/src/scan/way.rs`) records only the
first id per literal and matching compares ids, so a later dictionary entry
with identical text is missed.

## BUG-008 - Way admission tickets release before the memory they admit is freed

Reported by the phase12-actors hunter. The relation tail, way processing,
ocean and assemble sites of this finding are fixed. Remaining: way admission
tickets cover block and plan bytes and release on result send, not covering
queued `way_puts`, emission scratch or coalescer buffers being written;
member-coordinate clones can stay queued after release. Proposed: hold the
ticket's credit until the memory it admitted is actually released.

---

# Emission and lines

## BUG-009 - Point and line tile enumeration ignores the clip buffer

Reported by the emission and line-kernels hunters. Point and line emission
enumerates tiles from the unbuffered bbox (`geometry/tiles.rs`) while line
clipping uses buffered rectangles and polygon coverage includes the buffer
(`pyramid.rs`). A point or line just inside one tile is never emitted into a
neighbour whose buffer contains it. The code establishes the omission; a
visible rendering defect was not established. Fixing it changes output.

---

# Polygon engine

## BUG-014 - The fast rectangle clipper drops tiny contours the exact path keeps

Reported by the pyramid hunter. `clip_shape_rect_fast` drops outer and hole
contours below `Area::ONE` while the exact fallback clips with `Area::ZERO`
(`pyramid.rs`). Integer true area floors doubled area over two
(`geometry/polygon.rs`), so a nondegenerate triangle with doubled area 1 is
discarded on the fast path, and a tiny hole can vanish from base-grid
descendant geometry before the requested zoom's area policy runs.

## BUG-015 - Window thinning drops source-junction pins

Reported by the pyramid hunter. The first simplification pass pins
`params.pins`; the window-thinning pass (`thin_window_runs`) builds a new mask
of only window-run endpoints and simplifies the whole shape, so a protected
interior junction can be removed whenever any part of the ring triggers
thinning. Whether a shared boundary actually breaks depends on the neighbour.

## BUG-016 - A singleton root is emitted without clipping to its buffered rectangle

Reported by the pyramid hunter. `root_bisect` returns immediately for a
one-cell range (`pyramid.rs`). World-clamped root indices do not establish
containment for geometry crossing the world edge, so an antimeridian-shifted
polygon can reach emission outside its buffer. Separately, root selection uses
zero margin, so buffer-only neighbouring roots are omitted; changing that
changes tile presence.

## BUG-017 - Quantization rejects self-crossing rings with cancelling signed area

Reported by the pyramid hunter. `ring_is_valid` (`int_ocean.rs`) rejects zero
signed shoelace area, but a self-crossing ring can cancel to zero while
enclosing nonempty NonZero regions, so it is discarded before normalization
could repair it.
