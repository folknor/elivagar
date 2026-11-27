//! Mapbox Vector Tile protobuf encoding from the shared tile model, with
//! extent 4096. [`message`] owns protobuf message reading.
//!
//! Polygon encoding preserves the delta cursor across `ClosePath` as
//! required by MVT spec section 4.3.3.3. See [`decode`] for the matching
//! command decoder and the need for a consumer-path check.
//!
//! The world-ocean artifact caches these encoded tiles. Changes to durable
//! ocean tile bytes require bumping `OCEAN_POLICY_VERSION` in `ocean/policy.rs`
//! so artifact interiors and computed boundary tiles use the same encoding.

use crate::geometry::tiles::grid::EXTENT as MVT_EXTENT;
#[cfg(test)]
pub(crate) use crate::tile_model::Feature;
pub(crate) use crate::tile_model::commands as decode;
use crate::tile_model::commands::{command, zigzag};
pub(crate) use crate::tile_model::{GeomType, LayerBuilder, Value};
use protohoggr::{
    WIRE_64BIT, encode_bytes_field_always, encode_packed_uint32, encode_tag,
    encode_varint_field_always,
};
pub(crate) mod message;

const MVT_VERSION: u64 = 2;

/// The most rings one CLASSIFIED POLYGON may carry - MapLibre's
/// classifyRings clamps `EARCUT_MAX_RINGS = 500` per polygon (an outer plus
/// its following opposite-wound holes), NOT per feature, and silently drops
/// all but the 500 largest rings of any polygon over it. Rings lost that way
/// are invisible to every other consumer and to the earcut oracle, which only
/// ever sees the retained ones.
///
/// Concatenating already-safe polygons into one multi-geometry feature is
/// therefore harmless: each outer starts a new polygon with its own budget.
/// The cap binds at emission, where a single normalized shape (one outer plus
/// N holes) becomes one classified polygon - see the rect-bisection partition
/// in the geometry pyramid.
///
/// The mirror instrument is `scripts/validate/ring-cap-census.mjs`, which
/// groups rings with the same verbatim classifyRings and gates at 0 polygons
/// over this number.
pub const MAX_FEATURE_RINGS: usize = 500;

/// Reusable scratch buffers for MVT encoding, avoiding per-feature allocations.
pub struct EncodeScratch {
    layer_buf: Vec<u8>,
    feat_buf: Vec<u8>,
    val_buf: Vec<u8>,
    packed: Vec<u8>,
    tag_vals: Vec<u32>,
    /// Sorted key permutation: sorted_keys[new_idx] = old_idx.
    sorted_keys: Vec<u32>,
    /// Inverse key map: key_remap[old_idx] = new_idx.
    key_remap: Vec<u32>,
    /// Sorted value permutation: sorted_vals[new_idx] = old_idx.
    sorted_vals: Vec<u32>,
    /// Inverse value map: val_remap[old_idx] = new_idx.
    val_remap: Vec<u32>,
}

impl EncodeScratch {
    pub fn new() -> Self {
        Self {
            layer_buf: Vec::new(),
            feat_buf: Vec::new(),
            val_buf: Vec::new(),
            packed: Vec::new(),
            tag_vals: Vec::new(),
            sorted_keys: Vec::new(),
            key_remap: Vec::new(),
            sorted_vals: Vec::new(),
            val_remap: Vec::new(),
        }
    }
}

/// Sort key for Value: groups by type discriminant, then by canonical value.
/// Clusters same-type values together in the protobuf value table so gzip
/// sees longer runs of similar byte patterns.
/// Active type ranks stay unchanged when unsupported variants are removed.
fn value_sort_key(v: &Value) -> (u8, u64, &str) {
    match v {
        Value::String(s) => (0, 0, s.as_str()),
        Value::Double(d) => (2, d.to_bits(), ""),
        #[allow(clippy::cast_sign_loss)]
        Value::Int(i) => (3, *i as u64, ""),
        Value::Bool(b) => (6, u64::from(*b), ""),
    }
}

fn encode_layer(layer: &LayerBuilder, buf: &mut Vec<u8>, s: &mut EncodeScratch) {
    s.layer_buf.clear();
    let keys = layer.keys();
    let values = layer.values();

    // Build sorted key permutation (alphabetical) and inverse remap.
    s.sorted_keys.clear();
    s.sorted_keys
        .extend((0..keys.len()).map(|i| u32::try_from(i).expect("MVT key index exceeds uint32")));
    s.sorted_keys
        .sort_by(|&a, &b| keys[a as usize].cmp(&keys[b as usize]));
    s.key_remap.clear();
    s.key_remap.resize(keys.len(), 0);
    for (new_idx, &old_idx) in s.sorted_keys.iter().enumerate() {
        s.key_remap[old_idx as usize] =
            u32::try_from(new_idx).expect("MVT canonical index exceeds uint32");
    }

    // Build sorted value permutation (by type then canonical value) and inverse remap.
    s.sorted_vals.clear();
    s.sorted_vals.extend(
        (0..values.len()).map(|i| u32::try_from(i).expect("MVT value index exceeds uint32")),
    );
    s.sorted_vals.sort_by(|&a, &b| {
        value_sort_key(&values[a as usize]).cmp(&value_sort_key(&values[b as usize]))
    });
    s.val_remap.clear();
    s.val_remap.resize(values.len(), 0);
    for (new_idx, &old_idx) in s.sorted_vals.iter().enumerate() {
        s.val_remap[old_idx as usize] =
            u32::try_from(new_idx).expect("MVT canonical index exceeds uint32");
    }

    // field 1: name
    encode_bytes_field_always(&mut s.layer_buf, 1, layer.name().as_bytes());

    // field 2: features (tag indices remapped to sorted positions)
    for f in layer.features() {
        s.feat_buf.clear();
        if let Some(id) = f.id {
            encode_varint_field_always(&mut s.feat_buf, 1, id);
        }
        if !f.tags.is_empty() {
            s.tag_vals.clear();
            s.tag_vals.extend(
                f.tags
                    .iter()
                    .flat_map(|&(k, v)| [s.key_remap[k as usize], s.val_remap[v as usize]]),
            );
            encode_packed_uint32(&mut s.feat_buf, &mut s.packed, 2, &s.tag_vals);
        }
        encode_varint_field_always(&mut s.feat_buf, 3, f.geom_type as u64);
        if !f.geometry.is_empty() {
            encode_packed_uint32(&mut s.feat_buf, &mut s.packed, 4, &f.geometry);
        }
        encode_bytes_field_always(&mut s.layer_buf, 2, &s.feat_buf);
    }

    // field 3: keys (sorted alphabetically)
    for &old_idx in &s.sorted_keys {
        encode_bytes_field_always(&mut s.layer_buf, 3, keys[old_idx as usize].as_bytes());
    }

    // field 4: values (sorted by type then value)
    for &old_idx in &s.sorted_vals {
        s.val_buf.clear();
        encode_value(&mut s.val_buf, &values[old_idx as usize]);
        encode_bytes_field_always(&mut s.layer_buf, 4, &s.val_buf);
    }

    // field 5: extent
    encode_varint_field_always(
        &mut s.layer_buf,
        5,
        u64::try_from(MVT_EXTENT).expect("tile extent is positive"),
    );
    // field 15: version
    encode_varint_field_always(&mut s.layer_buf, 15, MVT_VERSION);

    // Write as field 3 (Tile.layers) length-delimited
    encode_bytes_field_always(buf, 3, &s.layer_buf);
}

// ---------------------------------------------------------------------------
// Top-level encoder
// ---------------------------------------------------------------------------

#[cfg(test)]
pub fn encode_tile(layers: &[&LayerBuilder]) -> Vec<u8> {
    let mut scratch = EncodeScratch::new();
    let mut buf = Vec::with_capacity(1 << 16);
    encode_tile_into(&mut buf, layers, &mut scratch);
    buf
}

/// Encode layers into a caller-provided buffer, avoiding per-tile allocation.
#[hotpath::measure]
pub fn encode_tile_into(buf: &mut Vec<u8>, layers: &[&LayerBuilder], scratch: &mut EncodeScratch) {
    buf.clear();
    for layer in layers {
        if !layer.is_empty() {
            encode_layer(layer, buf, scratch);
        }
    }
}

// ---------------------------------------------------------------------------
// Geometry command encoding
// ---------------------------------------------------------------------------

pub fn encode_point(buf: &mut Vec<u32>, x: i32, y: i32) {
    buf.clear();
    buf.push(command(1, 1)); // MoveTo, count=1
    buf.push(zigzag(x));
    buf.push(zigzag(y));
}

pub fn encode_linestring(buf: &mut Vec<u32>, coords: &[(i32, i32)]) {
    buf.clear();
    if coords.len() < 2 {
        return;
    }
    buf.reserve(3 + (coords.len() - 1) * 2);
    // MoveTo first point
    buf.push(command(1, 1));
    buf.push(zigzag(coords[0].0));
    buf.push(zigzag(coords[0].1));
    // LineTo remaining points, skipping consecutive duplicates
    let lineto_pos = buf.len();
    buf.push(0); // placeholder for LineTo command (patched below)
    let mut cx = coords[0].0;
    let mut cy = coords[0].1;
    let mut count = 0u32;
    for &(x, y) in &coords[1..] {
        if x == cx && y == cy {
            continue;
        }
        buf.push(zigzag(x - cx));
        buf.push(zigzag(y - cy));
        cx = x;
        cy = y;
        count += 1;
    }
    if count < 1 {
        buf.clear(); // degenerate: all points collapsed to one
        return;
    }
    #[allow(clippy::cast_possible_truncation)]
    {
        buf[lineto_pos] = command(2, count);
    }
}

// Production polygon encoding goes through `encode_polygon_ranges`; this
// slice-of-rings form survives for the decoder round-trip tests in
// mvt::decode after its last production caller (the seam-reconcile
// re-encode) was deleted.
#[cfg_attr(not(test), allow(dead_code))]
pub fn encode_polygon(buf: &mut Vec<u32>, rings: &[&[(i32, i32)]]) {
    buf.clear();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    for ring in rings {
        encode_polygon_ring(buf, ring, &mut cx, &mut cy);
    }
}

pub fn encode_polygon_ranges(
    buf: &mut Vec<u32>,
    points: &[(i32, i32)],
    ranges: &[std::ops::Range<usize>],
) {
    buf.clear();
    let mut cx: i32 = 0;
    let mut cy: i32 = 0;
    for range in ranges {
        encode_polygon_ring(buf, &points[range.clone()], &mut cx, &mut cy);
    }
}

fn encode_polygon_ring(buf: &mut Vec<u32>, ring: &[(i32, i32)], cx: &mut i32, cy: &mut i32) {
    if ring.len() < 4 {
        return;
    }
    let points = &ring[..ring.len() - 1];
    // Save state in case we need to discard a degenerate ring.
    let save_len = buf.len();
    let save_cx = *cx;
    let save_cy = *cy;
    // MoveTo first point.
    buf.push(command(1, 1));
    buf.push(zigzag(points[0].0 - *cx));
    buf.push(zigzag(points[0].1 - *cy));
    *cx = points[0].0;
    *cy = points[0].1;
    // LineTo remaining, skipping consecutive duplicates.
    let lineto_pos = buf.len();
    buf.push(0);
    let mut count = 0u32;
    for &(x, y) in &points[1..] {
        if x == *cx && y == *cy {
            continue;
        }
        buf.push(zigzag(x - *cx));
        buf.push(zigzag(y - *cy));
        *cx = x;
        *cy = y;
        count += 1;
    }
    if count < 2 {
        buf.truncate(save_len);
        *cx = save_cx;
        *cy = save_cy;
        return;
    }
    #[allow(clippy::cast_possible_truncation)]
    {
        buf[lineto_pos] = command(2, count);
    }
    // ClosePath. Per MVT spec 4.3.3.3 ClosePath does NOT change the
    // cursor: the next ring's MoveTo is relative to this ring's LAST
    // LineTo vertex (cx/cy already hold it). For months this encoder
    // reset the cursor to the ring's MoveTo instead - displacing every
    // ring after the first in spec-compliant decoders (MapLibre) while
    // our own symmetric decoders round-tripped it invisibly.
    buf.push(command(7, 1));
}

fn encode_value(buf: &mut Vec<u8>, val: &Value) {
    match val {
        Value::String(s) => encode_bytes_field_always(buf, 1, s.as_bytes()),
        Value::Double(d) => {
            encode_tag(buf, 3, WIRE_64BIT);
            buf.extend_from_slice(&d.to_le_bytes());
        }
        #[allow(clippy::cast_sign_loss)]
        Value::Int(i) => encode_varint_field_always(buf, 4, *i as u64),
        Value::Bool(b) => encode_varint_field_always(buf, 7, u64::from(*b)),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
