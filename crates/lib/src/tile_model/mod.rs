//! Shared layer and feature storage used by tile assembly and both encoders.
//! Layer builders intern attribute keys and values. Geometry uses the
//! delta-encoded stream handled by [`commands`]. The [`merge`] module
//! combines same-attribute geometries and merges eligible lines.

// FxHashMap (rustc-hash) is load-bearing twice over, and only one of the two is
// about speed.
//
// Determinism: Fx is fixed-seed, so iteration order is a function of the
// insertion sequence alone. std's HashMap seeds RandomState per process, so
// iterating one can reorder output between two runs of the same binary on the
// same input - which would break the byte-identity that regress depends on.
// Swapping back to std::collections::HashMap is therefore NOT a safe revert; it
// is banned in clippy.toml for this reason.
//
// Speed: non-cryptographic hash ~3x faster than std SipHash for small keys.
// Safe here because keys are short strings and interned integers - no
// adversarial input. Tradeoff: weaker collision resistance, irrelevant for tile
// encoding.
use rustc_hash::FxHashMap;
use std::hash::{Hash, Hasher};

pub(crate) mod commands;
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

// Manual PartialEq+Eq+Hash: can't derive because f32/f64 don't impl Eq/Hash.
// Using to_bits() for floats gives bitwise equality, which is correct for
// tile value interning (we want exact dedup, not fuzzy float comparison).
// This also makes PartialEq consistent with Hash (both use to_bits()),
// satisfying the Eq contract even for NaN values.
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

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Value::String(s) => s.hash(state),
            Value::Double(f) => f.to_bits().hash(state),
            Value::Int(i) => i.hash(state),
            Value::Bool(b) => b.hash(state),
        }
    }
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
    keys: Vec<String>,
    key_map: FxHashMap<String, u32>,
    values: Vec<Value>,
    value_map: FxHashMap<Value, u32>,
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
            key_map: FxHashMap::default(),
            values: Vec::new(),
            value_map: FxHashMap::default(),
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

    // MVT tag indices are uint32 on the wire. Keep the intern tables, tags
    // and canonical remaps at that width, and reject an unrepresentable index
    // before inserting it rather than aliasing an existing entry.
    pub fn intern_key(&mut self, key: &str) -> u32 {
        if let Some(&idx) = self.key_map.get(key) {
            return idx;
        }
        let idx = u32::try_from(self.keys.len()).expect("MVT key index exceeds uint32");
        let owned = key.to_string();
        self.key_map.insert(owned.clone(), idx);
        self.keys.push(owned);
        idx
    }

    pub fn intern_value(&mut self, val: Value) -> u32 {
        // Route string values through the borrowed-str path to keep
        // string_value_map and value_map consistent.
        if let Value::String(ref s) = val {
            return self.intern_string_value(s);
        }
        if let Some(&idx) = self.value_map.get(&val) {
            return idx;
        }
        let idx = u32::try_from(self.values.len()).expect("MVT value index exceeds uint32");
        self.value_map.insert(val.clone(), idx);
        self.values.push(val);
        idx
    }

    /// Intern a string value by borrowed `&str`, avoiding allocation on cache hit.
    /// Same pattern as `intern_key`: `HashMap<String, u32>` supports `get(&str)`
    /// because `String: Borrow<str>`.
    // Two owned Strings needed on miss: HashMap key + Value enum. Can't avoid
    // without redesigning the interning data structure.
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
// Test accessors (expose private fields for cross-module test assertions)
// ---------------------------------------------------------------------------

#[cfg(test)]
impl LayerBuilder {
    /// Number of features added to this layer.
    pub fn test_feature_count(&self) -> usize {
        self.features.len()
    }

    /// Access the i-th feature (panics if out of range).
    pub fn test_feature(&self, i: usize) -> &Feature {
        &self.features[i]
    }

    /// Resolve a key index to its string.
    pub fn test_key(&self, idx: u32) -> &str {
        &self.keys[idx as usize]
    }

    /// Resolve a value index to its `Value`.
    pub fn test_value(&self, idx: u32) -> &Value {
        &self.values[idx as usize]
    }
}
