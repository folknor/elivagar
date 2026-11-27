//! Shared layer and feature storage used by tile assembly and both encoders.
//! Layer builders intern attribute keys and values. Geometry uses the
//! delta-encoded stream handled by [`commands`]. The [`merge`] module
//! combines same-attribute geometries and merges eligible lines.

use crate::shortbread::AttrKey;
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;

pub(crate) mod commands;
pub(crate) mod consumer_limits;
pub(crate) mod merge;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum GeomType {
    Point = 1,
    LineString = 2,
    Polygon = 3,
}

#[derive(Clone, Debug)]
pub enum Value {
    String(String),
    Double(f64),
    Int(i64),
    Bool(bool),
}

// Compare doubles by their encoded bits, including NaN payloads and signed zero.
impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::String(a), Value::String(b)) => a == b,
            (Value::Double(a), Value::Double(b)) => a.to_bits() == b.to_bits(),
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value {}

#[derive(PartialEq, Eq, Hash)]
enum ScalarValue {
    DoubleBits(u64),
    Int(i64),
    Bool(bool),
}

pub struct Feature {
    pub id: Option<u64>,
    pub geom_type: GeomType,
    pub geometry: Vec<u32>,
    pub tags: Vec<(u32, u32)>,
}
const _: () = assert!(std::mem::size_of::<Feature>() == 72);

/// Scratch buffers for geometry merging, reused across the merged runs and
/// layers of one tile. Assembly builds one per tile and drops it with the
/// tile: a per-thread pool grew to the fattest tile each worker ever saw.
pub struct MergeScratch {
    indices: Vec<usize>,
    pub(crate) geom: Vec<u32>,
}

impl MergeScratch {
    pub fn new() -> Self {
        Self {
            indices: Vec::new(),
            geom: Vec::new(),
        }
    }
}

/// Reusable scratch buffers for line merging.
pub struct LineMergeScratch {
    segments: Vec<Vec<crate::geometry::overlay::IntPoint>>,
    merge: crate::geometry::line_merge::LineMergeBuffers,
    encode_buf: Vec<u32>,
}

impl LineMergeScratch {
    pub fn new() -> Self {
        Self {
            segments: Vec::new(),
            merge: crate::geometry::line_merge::LineMergeBuffers::default(),
            encode_buf: Vec::new(),
        }
    }
}

pub struct LayerBuilder {
    name: String,
    features: Vec<Feature>,
    // Keep both tables in first-seen order. The indices and maps only look up
    // positions in these tables.
    keys: Vec<String>,
    attr_key_indices: [Option<u32>; AttrKey::ALL.len()],
    #[cfg(test)]
    fixture_key_indices: FxHashMap<String, u32>,
    values: Vec<Value>,
    scalar_value_map: FxHashMap<ScalarValue, u32>,
    string_value_map: FxHashMap<String, u32>,
}

// ---------------------------------------------------------------------------
// LayerBuilder
// ---------------------------------------------------------------------------

impl LayerBuilder {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            features: Vec::new(),
            keys: Vec::new(),
            attr_key_indices: [None; AttrKey::ALL.len()],
            #[cfg(test)]
            fixture_key_indices: FxHashMap::default(),
            values: Vec::new(),
            scalar_value_map: FxHashMap::default(),
            string_value_map: FxHashMap::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.features.is_empty()
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn features(&self) -> &[Feature] {
        &self.features
    }

    pub(crate) fn keys(&self) -> &[String] {
        &self.keys
    }

    pub(crate) fn values(&self) -> &[Value] {
        &self.values
    }

    // Assembly currently passes the name of a decoded AttrKey. Test fixtures
    // can also supply names outside the Shortbread schema.
    pub fn intern_key(&mut self, key: &str) -> u32 {
        match AttrKey::from_name(key) {
            Some(key) => self.intern_attr_key(key),
            #[cfg(test)]
            None => self.intern_fixture_key(key),
            #[cfg(not(test))]
            None => unreachable!("sort record key {key:?} must be in the Shortbread schema"),
        }
    }

    pub(crate) fn intern_attr_key(&mut self, key: AttrKey) -> u32 {
        let slot = &mut self.attr_key_indices[key as usize];
        if let Some(idx) = *slot {
            return idx;
        }
        // MVT tags and the canonical remaps use uint32 table indices.
        let idx = u32::try_from(self.keys.len()).expect("MVT key index exceeds uint32");
        self.keys.push(key.name().to_owned());
        *slot = Some(idx);
        idx
    }

    #[cfg(test)]
    fn intern_fixture_key(&mut self, key: &str) -> u32 {
        if let Some(&idx) = self.fixture_key_indices.get(key) {
            return idx;
        }
        let idx = u32::try_from(self.keys.len()).expect("MVT key index exceeds uint32");
        self.keys.push(key.to_owned());
        self.fixture_key_indices.insert(key.to_owned(), idx);
        idx
    }

    pub fn intern_value(&mut self, val: Value) -> u32 {
        let scalar = match val {
            Value::String(ref s) => return self.intern_string_value(s),
            Value::Double(d) => ScalarValue::DoubleBits(d.to_bits()),
            Value::Int(i) => ScalarValue::Int(i),
            Value::Bool(b) => ScalarValue::Bool(b),
        };
        match self.scalar_value_map.entry(scalar) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let idx = u32::try_from(self.values.len()).expect("MVT value index exceeds uint32");
                self.values.push(val);
                entry.insert(idx);
                idx
            }
        }
    }

    /// Look up borrowed strings without allocating on a hit.
    pub fn intern_string_value(&mut self, s: &str) -> u32 {
        if let Some(&idx) = self.string_value_map.get(s) {
            return idx;
        }
        let idx = u32::try_from(self.values.len()).expect("MVT value index exceeds uint32");
        let owned = s.to_string();
        self.values.push(Value::String(owned.clone()));
        self.string_value_map.insert(owned, idx);
        idx
    }

    pub fn add_feature(&mut self, feature: Feature) {
        self.features.push(feature);
    }
}

// ---------------------------------------------------------------------------
// Compatibility accessors for tests outside the tile model
// ---------------------------------------------------------------------------

#[cfg(test)]
impl LayerBuilder {
    /// Number of features added to this layer.
    pub fn test_feature_count(&self) -> usize {
        self.features().len()
    }

    /// Access the i-th feature (panics if out of range).
    pub fn test_feature(&self, i: usize) -> &Feature {
        &self.features()[i]
    }

    /// Resolve a key index to its string.
    pub fn test_key(&self, idx: u32) -> &str {
        &self.keys()[usize::try_from(idx).expect("key index fits usize")]
    }

    /// Resolve a value index to its `Value`.
    pub fn test_value(&self, idx: u32) -> &Value {
        &self.values()[usize::try_from(idx).expect("value index fits usize")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_value_indices_cross_u16_boundary() {
        let mut layer = LayerBuilder::new("numeric");
        for i in 0..65_537_u32 {
            let value = Value::Int(i64::from(i));
            assert_eq!(layer.intern_value(value.clone()), i);
            let index = usize::try_from(i).expect("fixture index fits usize");
            assert_eq!(layer.values()[index], value);
        }
        assert_eq!(layer.intern_value(Value::Int(65_536)), 65_536);
    }

    #[test]
    fn repeated_keys_reuse_their_first_index() {
        let mut layer = LayerBuilder::new("test");
        let k1 = layer.intern_key("name");
        let k2 = layer.intern_key("highway");
        let k3 = layer.intern_key("name");
        assert_eq!(k1, 0);
        assert_eq!(k2, 1);
        assert_eq!(k3, 0); // dedup
    }

    #[test]
    fn repeated_values_reuse_their_first_index() {
        let mut layer = LayerBuilder::new("test");
        let v1 = layer.intern_value(Value::String("residential".into()));
        let v2 = layer.intern_value(Value::Bool(true));
        let v3 = layer.intern_value(Value::String("residential".into()));
        assert_eq!(v1, 0);
        assert_eq!(v2, 1);
        assert_eq!(v3, 0); // dedup
    }

    #[test]
    fn key_indices_follow_first_use_across_entry_points() {
        let mut layer = LayerBuilder::new("streets");
        assert_eq!(layer.intern_attr_key(AttrKey::Surface), 0);
        assert_eq!(layer.intern_key("fixture_key"), 1);
        assert_eq!(layer.intern_key("kind"), 2);
        assert_eq!(layer.intern_key("surface"), 0);
        assert_eq!(layer.intern_attr_key(AttrKey::Kind), 2);
        assert_eq!(layer.intern_key("fixture_key"), 1);
        assert_eq!(layer.keys(), ["surface", "fixture_key", "kind"]);
    }

    #[test]
    fn value_indices_follow_first_use_and_preserve_float_bits() {
        let mut layer = LayerBuilder::new("test");
        let values = [
            Value::Double(-0.0),
            Value::String("one".to_owned()),
            Value::Bool(true),
            Value::Int(1),
            Value::Double(0.0),
            Value::Double(f64::from_bits(0x7ff8_0000_0000_0001)),
            Value::Double(f64::from_bits(0x7ff8_0000_0000_0002)),
        ];
        assert_eq!(layer.intern_value(values[0].clone()), 0);
        assert_eq!(layer.intern_string_value("one"), 1);
        for (idx, value) in (2_u32..).zip(&values[2..]) {
            assert_eq!(layer.intern_value(value.clone()), idx);
        }
        for (idx, value) in (0_u32..).zip(&values) {
            assert_eq!(layer.intern_value(value.clone()), idx);
        }
        assert_eq!(layer.values(), values);
    }
}
