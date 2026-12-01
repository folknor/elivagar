# Coordinate spaces

Geometry moves through geographic, projected, integer, tile-local, and archive
ordering spaces. Keep rendered pixels distinct from MVT extent units: one tile
is 256 rendered pixels wide but 4096 MVT extent units wide, so one rendered
pixel is 16 extent units.

## Spaces

| Space | Representation | Meaning |
|---|---|---|
| Geographic e7 | Signed integer latitude and longitude, degrees multiplied by 10,000,000 | The fixed-point coordinates read from OSM data. |
| Geographic degrees | Floating-point latitude and longitude | The input to the exact projection helper and the degree values represented by e7 coordinates. |
| EPSG:3857 | Floating-point metres | Web Mercator metres, centered on the world origin. |
| Normalized Mercator, wrapped | `Point { x, y }` floats | Normalized Mercator runs west to east in x and north to south in y. Derived point emission reduces x modulo 1. The projected latitude clamp permits y within 1e-8 of the world boundary. |
| Normalized Mercator, unwrapped | `Point { x, y }` floats | The same projected coordinates with x allowed outside [0, 1] for antimeridian paths and their shifted copies. Ocean shapefile points can lie in [-1, 2]. |
| Base pixel grid, or base integer grid | Signed integer x and y | Normalized Mercator quantized at the grid's maximum zoom, in MVT extent units at that zoom: the profile's top zoom for OSM geometry, the pass maximum for ocean. These units are not 256-pixel rendered pixels. |
| Zoom pixel grid, or zoom integer grid | Signed integer x and y | Base integer coordinates rescaled to zoom z. A tile spans 4096 units on each axis. |
| Tile-local MVT coordinates | Signed integer x and y | Zoom-grid coordinates minus the selected tile origin. Buffered geometry may lie outside the usual 0 to 4096 tile square. |
| Tile address | `(z, x, y)` | A zoom and a coordinate in that zoom's `2^z` by `2^z` tile matrix. |
| Hilbert tile id | Unsigned integer | PMTiles ordering id derived from a tile address. It orders tiles along a Hilbert curve within each zoom and places zooms in consecutive ranges. |
| Sort key | Unsigned 64-bit integer | A Hilbert tile id followed by the layer byte and a 16-bit paint rank. |
| Sort partition id | Unsigned integer | An ordered bucket derived from the zoom and the high-order Hilbert id range. It groups sort records for storage and assembly; it is not a tile address. |
| Vertex identity | Endpoint node id with exact E7 position, exact E7 position, or base-grid integer pair | Relation joins first use node ids checked against their E7 positions. Salvage, longitude lifting, parity network membership and source pin detection use exact E7. The polygon pyramid looks up pins by base cell. |

## Geographic and projected coordinates

The e7 reader values represent degrees as `value / 10,000,000`. Projection
maps longitude to `x = (longitude + 180) / 360`. Latitude is clamped to the
Web Mercator limit, then maps to
`y = 0.5 - ln(tan(phi) + sec(phi)) / (2 * pi)`, where `phi` is latitude in
radians. The hot e7 path uses a latitude lookup table with interpolation; the
exact floating-point helper uses the formula directly.

EPSG:3857 metres convert to normalized Mercator using the Web Mercator world
circumference `C`:

```text
x = (east_m + C / 2) / C
y = (C / 2 - north_m) / C
```

Longitude lifting uses integer E7 deltas. An edge wraps by one world when
its absolute delta exceeds 1,800,000,000 E7 units. An exact half-world edge
keeps its signed delta. One world is 3,600,000,000 E7 units. The projection
uses the wrapped coordinate, then adds the integer world offset to x.
The data carries nothing else to choose between the two arcs of a
half-world edge, so the spelling of a seam vertex decides it: a closed
way through longitude 0, +180 and -90 winds one world, while the same
ring written with -180 closes with zero net and keeps its interior.
A closed way with zero net winding fills and measures as its lifted ring
however many worlds that ring spans; ways get no span-based refusal. When
the source ring is simple on the longitude-periodic cylinder, its lift
and every whole-world translate are disjoint curves of equal area, so the
copies' interiors are disjoint and together are exactly the cylinder
region. Copies overlap only when the source ring is not simple there,
which is invalid input left unchecked like a planar self-intersection.
The whole-copy coordinate-interval refusal under "Tile coordinates" still
applies.
For a derived point, `x.rem_euclid(1)` returns x to one world copy. OSM
nodes retain their projected x.

Relation assembly first joins explicit-role members on node id and exact E7
position, then tries exact E7 within the same role, then exact E7 across all
remaining roles. Each pass removes leaves and bridges and drops canonical
chains until the graph has even degree. Duplicate members count once for
assembly. Conflicting explicit roles defer to containment when the cycle
has no agreed explicit role.

Selected cycles sharing any exact E7 vertex form a longitude lift group.
The least (longitude, latitude) vertex anchors each group at offset zero.
A conflicting lift or a span of at least one world refuses the entire
relation and increments `multipolygon_winding_relations`. If quantization
cannot represent a lifted vertex or aligned region, the whole relation is
refused and counted in `multipolygon_unrepresentable_relations`. A refused
relation is absent from every relation-fed layer; the ocean path does not
use relation assembly and is unaffected. Winding closed ways are not
refused as lines; their interior-dependent matches are (see below).

Blank and conflicting cycle roles use containment depth on lifted Mercator
coordinates before quantization. Each candidate pair aligns by the nearest
whole-world bbox-centre shift. The containment test uses one off-boundary
vertex or edge midpoint. Member edges should meet only at endpoints and
should avoid overlaps and retracing, and no two cycles may cross, judged on
the aligned lifted Mercator cycles the test reads. A crossing at a shared
node, where the edges of two cycles alternate around it, violates this as
much as a crossing through edge interiors, and projection can make cycles
cross that do not cross with straight segments in longitude and latitude.
Under this precondition any off-boundary point decides depth correctly.
A crossing pair has no nesting depth that recovers the intended fill, so
the test stays a single sample rather than a full crossing check: inputs
that violate these conditions still produce deterministic fill, with
unspecified inferred roles, and the integer half-area rule for inners does
not repair them. In the mixed-role pass, explicit role continuity
takes precedence at a junction. Canonical chain order decides remaining
ties, and the resulting cycle split can affect inferred roles.

Outer cycles fill by integer parity only within a parity unit: a member way
that closes on itself is a unit alone, and walked cycles share a unit when
they lie in one vertex-biconnected block of their pass's chain graph, where
the pairing of chains at a junction is the walk's choice rather than the
mapper's. Separate units are separate regions, so outers of one relation
that overlap or nest both fill where they are drawn, as a nonzero renderer
fills two overlapping polygons; they are not merged into one geometry, and
the relation's area counts an overlap once per outer. Inner cycles with a
shared exact E7 position fill together by integer parity, even when their
node ids differ. Integer
region containment assigns an inner to the smallest enclosing outer, or to
multiple overlapping outers when their union encloses it. An inner that
reaches past its outers stays a hole of the outers it overlaps while at
least half of its area lies inside their union, and the part outside them
fills nothing: quantization alone pushes a hole vertex mapped onto a shell
edge across that edge, so a sliver outside must not turn a hole into fill.
An inner with less than half its area inside is promoted to an outer and
counted in `multipolygon_orphan_inners`. A relation with no outer region
has nothing to promote against and emits nothing. Each outer minus its
assigned inner regions goes directly into the polygon pyramid. Relation
world copies translate each normalized component and its pins together by
whole base-grid worlds.

## Tile coordinates

OSM lines, points and polygons quantize each normalized Mercator coordinate
`v` to the z14 base grid as `round(v * 2^26)`. For an ocean grid whose
maximum zoom is M, the scale is `2^(M + 12)`. Rounding is to nearest, with
exact halves away from zero. Every coordinate must be finite and round into
the overlay interval `[-2^30, 2^30 - 1]`. OSM line and polygon emitters
count and refuse a world copy whose vertices exceed that interval. Way copies
quantize after their Mercator shift. The ocean shapefile reader requires
normalized coordinates in `[-1, 2]`.

One tile at zoom z spans `4096 * 2^(M - z)` base units. The zoom grid uses
`shift_round` by `M - z` bits, with exact halves again rounded away from
zero. At M the base coordinate carries through directly. Subtract
`(tx * 4096, ty * 4096)` from the zoom-grid coordinate to get its tile-local
MVT position.

A point belongs to the tile selected by flooring each projected coordinate
times `2^z` and clamping to the finite world. Admission on each axis allows
`[-1e-8, 1 + 1e-8]` to accommodate the projected polar edge. Points have
no clipping buffer. A point in the west tile can round to its east edge
and encode as 4096.

The buffer is 8 rendered pixels, or 128 MVT extent units, on each tile edge.
Lines select cells from the simplified base bounding box. For each axis,
let `ts = 4096 << (14 - z)` and `b = 128 << (14 - z)`. The inclusive
indices are `(min - b - 1).div_euclid(ts)` through
`(max + b).div_euclid(ts)`, intersected with the world's tile indices.
An empty intersection on either axis covers no tiles.

A way is considered for emission in every whole-world x shift whose copy
meets the world, however far its lift reaches. Selection uses the base-grid
bounding box obtained by rounding the shifted Mercator extrema, the same
rounding the copy itself gets. A line copy is considered if that box meets
the closed world rectangle grown on every side by the tile buffer at the
lowest zoom of the layer and run window, so a line near the antimeridian
continues into the buffer of the edge tile across it. Simplification, cover
and clipping then decide per emitted zoom. A polygon copy is considered if
its box meets the open world interval on both axes, since a fill meeting a
tile only in its buffer adds no visible area. Relation components use the
same open test after integer world translation. Copies more than 17 worlds
out are not attempted: they put the base world's vertices outside the
overlay interval. Any other copy with a vertex outside that interval is
refused and counted whole, even where its visible part is representable.

That whole-copy refusal is the policy, a rendering limit rather than a
pending fix. The lifted way is kept in f64 and each copy is shifted and
then checked on its own, so a copy is lost only when one of its own
vertices rounds outside the interval: a way reaching roughly 15 worlds
beyond the world it is visible in. A lifted step is at most half a world,
so that takes dozens of same-sense seam crossings, such as a line with a
visible approach ending in a many-turn polar spiral. Rendering such a copy
would need its geometry reduced before it enters the i32 engine, for
example by clipping to a far window, which needs its own simplification
and line-identity rules and a revisited shift cap; that is not done. For
ways, the counters count attempted copies refused among the shifts within
the cap, per layer match, not lost visible geometry.

Lines clip in base space against each selected cell's closed buffered
rectangle. A bounding box wholly inside the rectangle takes the direct path.
A segment along a bound can emit on that bound, while a touch at a single
vertex contributes no edge. Quantization can move a near-boundary segment
onto the bound or change where it enters. Cut endpoints on the bounds
rescale to -128 or 4224 along the clipped axis.

The line clipper and polygon rectangle clipper share one crossing rule.
They order the endpoints by the clipped axis, then round the displacement
from the endpoint with smaller clipped coordinate to nearest, with ties away
from zero. Subtractions and rational products use i128. Opposite traversals
of the same edge give the same crossing. The line clipper applies it to the
original segment endpoints, using exact crossing parameters. The polygon
fast clipper cuts in four sequential passes, so on an edge cut by two lines
of one rect the second crossing is computed from the segment the first pass
left, whose endpoint is already rounded. Pyramid descent likewise clips the
rounded fragments of the parent cell. The topology engine crosses the
fragment edges it is given, subject to its own snapping and re-noding, and
its rounding depends on which segment it takes as the target: an
axis-aligned target rounds the displacement from its first endpoint with
ties toward zero, a diagonal target rounds the displacement magnitude up
at a tie. Which segment is the target follows the engine's segment order,
so the same subject edge crossing the same rect side can take either rule.

The fast clipper and the boolean fallback are chosen per shape, so two
neighbours sharing an edge can take different routes at the same cut, and
the routes can disagree in three ways. On an edge crossing one line of the
rect they agree except at exact half-unit ties: the triangle (10,10),
(51,30), (80,30) cut at y >= 20 crosses at x = 30.5, which the fast clipper
rounds to 31 and the engine, with the rect side as target, to 30. At a
corner cut the fast clipper's later pass computes the crossing from the
first pass's rounded point, or classifies that rounded point as inside and
emits no crossing at all, so the crossing can differ by tens of units along
the cut line for a shallow edge. And every route clips rounded parent
fragments, so even one route drifts from a direct clip of the same
geometry to the child rect, and later cuts re-round from diverged
endpoints: a constructed edge reaches about three units across the edge
inside the visible z14 tile from a one-unit corner difference at z11. No
general bound on the growth is known. Neither route carries the source
segment through descent; making two neighbours agree needs exact clip
state through descent with rounding only at emission, and a rounding
repair shared by both neighbours where independent rounding cannot keep
their boundary.

The polygon pyramid selects root cells from the unbuffered shape bounds.
As it descends, it intersects parent fragments with each child's buffered
rectangle. Lines and polygons can therefore emit buffer-only tiles.

## Archive and sort ordering

For a tile address `(z, x, y)`, the PMTiles id is
`(4^z - 1) / 3 + H(2^z, x, y)`, where `H` is the Hilbert distance in that
zoom's tile matrix. Zoom zero has tile id zero. This id is not an x/y encoding.
Ids exist for zooms 0 through 31; the first z32 id, `(4^32 - 1) / 3`, still
fits in 64 bits and is the exclusive end of the address space. A directory
entry or run reaching past it is malformed.

Two zoom domains share these ids. The archive domain is z0 through z31: the
tools that read any archive work in it. The profile domain is z0 through z14,
the Shortbread schema's top zoom. Every "last zoom" policy (no
simplification, no size filter, no line merging, the top compression tier)
asks about z14, and a run's configured zoom range is a truncation window over
the profile domain: lines and polygons are constructed over each layer's own
zoom range and only emission is restricted, so a narrowed archive holds
exactly the tiles a full build holds at those zooms. Computed ocean follows
the same rule on its own fixed grids: the low pass quantizes and descends on
the z7 grid from z0, the high pass on the z14 grid from z8, and the window
only decides which of those zooms are written.

The sort key is:

```text
(tile_id << 24) | (layer << 16) | paint_rank
```

The paint rank is 16 bits and the layer 8. The tile id field is 40 bits,
which would drop the high bits of an id above z19, so a key can be built only for a profile-domain
tile; anything beyond z14 is refused when the key is built and when it is
partitioned, never clamped. The layer byte is a Shortbread layer id, typed as
a layer when the key is built; a key read back from a sort chunk whose layer
byte names no layer is refused when assembly groups it into a tile.

Sort partitioning first identifies the zoom range containing the tile id,
then uses its high-order Hilbert range to select an ordered partition. The
split zoom is an implementation constant. Partition ids are for sort and
assembly grouping; use the tile address or Hilbert id when identifying a tile.

## Tolerance, area, and vertex identity

Each zoom below z14 simplifies the same quantized source line, keeping
pinned vertices. The exact segment-distance tolerance is
`16 << (14 - z)` base units. Every source vertex lies within that
tolerance of the simplified line before clipping and rescaling. At z14
the base line goes straight to clipping. A nonconstant closed line that
simplifies to its two-sweep chord keeps the out-and-back stroke. A clipped
piece emits only if it retains a nonzero edge after rescaling, so a chord
whose endpoints round together emits nothing at that zoom.

Below z14, the line merger sorts directed tile-local segments
lexicographically by their coordinate sequences before deduplication and
endpoint graph construction. If a segment and its reverse are both present,
the least supplied direction survives. A segment supplied in only one
direction retains that direction at deduplication. Chain traversal then
uses endpoint coordinates and the canonical segment indices.

For a fixed annotated base cycle, the choice of retained vertices is
independent of where the source starts. The anchor search and
Douglas-Peucker simplification use a canonical rotation ordered by
`(y, x, required)`. With injected shared-node pins, a start shared with
another way is pinned like any junction. Block-local pins (raw input)
cannot see junctions with ways in other blocks, so on that path a closed
line also requires its source start,
which makes raw-input output start-dependent by construction. A closed way
crossing the antimeridian lifts from the least rotation of its E7 cycle,
ordered by (longitude, latitude). A winding closed way, whose cycle
travels a net nonzero number of worlds, bounds no planar region. Its
polygon, centroid, point-on-surface and area-rule matches are refused,
one count per match in `osm_way_winding_interior_matches_refused`, so it
gets no fill, no interior label and no `way_area`. Its line matches draw
the open line it travels: from the canonical start round the cycle to that
start shifted by the net worlds, the real closing edge included. Its pins
rotate with it, the closing vertex's pin folds into the first vertex, and
on the block-local path the source start is pinned wherever it lands.

The same surviving source position in the same world copy and tile encodes
to the same integer pair across layers and geometry kinds. Pins,
simplification, clipping and tile admission decide which source vertices
survive. Computed centroids have their own positions, and low-zoom ocean
uses a separate z7 grid.

Integer polygon simplification works after rescaling to a zoom grid. Its
tolerance is measured in zoom-grid MVT extent units; 16 units equal one
rendered pixel. Integer polygon area filters compare square extent units.
The signed integer shoelace helper returns twice the signed area, while the
area filter compares the absolute area after dividing by two. The
Visvalingam threshold is in doubled triangle-area units. Do not compare these
integer quantities directly with normalized Mercator area or physical square
metres.

The `area_sq_meters` helper converts a normalized Mercator ring to square
metres by integrating the Mercator area element exactly along each straight
edge, which equals the spherical area of the rhumb-line polygon. The integral
multiplies only each edge's x delta, so a ring lifted by whole worlds measures
the same as its unlifted copy. This physical area is separate from the integer
grid area used by polygon filters.

Way pin masks stay index-parallel through quantization. Relation pins
recognize exact E7 positions visited by at least two member occurrences,
excluding each closing duplicate and keeping longitudes -180 and +180
distinct. After quantization, both use integer base-grid coordinate pairs.
A component vertex in the same base cell as a pin inherits the pin.

The implementation for these conversions lives in `geometry/projection.rs`,
`geometry/tiles.rs`, `geometry/line/`,
`geometry/poly/frame/` (`grid.rs` and `cell.rs`),
`geometry/multipolygon/` (`lift.rs` for the shared longitude lift),
`emit.rs`, `tiling.rs` (zoom domains, tile ids and the Hilbert
curve), and `sort/key.rs`.

The integer polygon path tags base polygons, rectangles and vertex pins with
their grid zoom. Quantization checks representability, and cells validate their
zoom and indices before descent. Each cell rescales its base fragments to
zoom coordinates and localizes them into typed tile geometry. Polygon parts
carry their outer or hole role. Line parts carry a flag at each endpoint
that lands on the buffered tile rectangle after localization and
consecutive duplicate removal. The flags apply at every zoom. Below z14
any flagged endpoint prevents a join through that coordinate.

Sort records store absolute tile-local coordinates and part descriptors.
The MVT encoder converts those coordinates to deltas when it writes the
tile.
