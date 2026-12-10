//! Binary feature payloads carried by external sort chunks from producers to
//! tile assembly. [`FeatureRecord`] borrows geometry and attribute bytes so
//! assembly can validate and intern attributes as it pushes into the tile model.
//!
//! The payload has no version byte. It is an internal format for scratch
//! chunks, including chunks reused after checkpoint validation on resume.
//!
//! ```text
//! u64   feature id
//! u8    geometry kind (1=point, 2=line, 3=polygon)
//! u32   part count
//! u32   point count
//! u32[] part descriptors (`Part::raw`)
//! (i32, i32)[] absolute tile-local points, x then y
//! u8    attribute count
//! per attribute:
//!   u8  key_id (shortbread::AttrKey discriminant)
//!   u8  value_type (0=string, 1=int, 2=bool, 3=float, 4=interned string)
//!   value bytes
//! ```

use crate::geometry::tile_geom::{GeomError, GeomKind, GeomView};
use crate::shortbread::{self, AttrKey, AttrValue, ValueType};
#[cfg(test)]
use crate::tile_model::GeomType;
use std::mem::{size_of, size_of_val};

const _: () = assert!(
    cfg!(target_endian = "little"),
    "wire format assumes little-endian"
);

// Attribute key ids are `shortbread::AttrKey` discriminants: the key schema
// declares each key's id, name and value type once, and the decoder checks a
// record's value type byte against that declaration.

/// Static value ID table for "kind" attribute values from the Shortbread schema.
/// Index = value_id (u8). Any edit, an append included, renumbers or adds
/// ids, so it moves `CHECKPOINT_VERSION`; a v-bump may also drop a value
/// the profile no longer emits.
///
/// This is a compression dictionary, not the schema: the vocabularies live
/// with their matchers as `wire_kinds!` enums in `shortbread`, and each
/// variant's `KindId` is computed from this table at compile time, so a kind
/// the profile emits cannot miss it and the encoder always writes the
/// interned form. The decoder still accepts a raw string (type 0) for `kind`.
/// A change to the table changes sort-record bytes, which tie-break equal
/// sort keys, so it moves `CHECKPOINT_VERSION`.
const KIND_VALUES: &[&str] = &[
    // Water
    "water",      // 0
    "glacier",    // 1
    "school",     // 2, a sites kind in the slot water's retired riverbank held
    "dock",       // 3
    "canal",      // 4
    "reservoir",  // 5
    "basin",      // 6
    "river",      // 7
    "stream",     // 8
    "ditch",      // 9
    "dam",        // 10
    "pier",       // 11
    "breakwater", // 12
    "groyne",     // 13
    // Land and sites
    "forest",                  // 14
    "farmland",                // 15
    "farmyard",                // 16
    "meadow",                  // 17
    "orchard",                 // 18
    "vineyard",                // 19
    "allotments",              // 20
    "brownfield",              // 21
    "cemetery",                // 22
    "commercial",              // 23
    "garages",                 // 24
    "grass",                   // 25
    "greenfield",              // 26
    "greenhouse_horticulture", // 27
    "industrial",              // 28
    "landfill",                // 29
    "plant_nursery",           // 30
    "quarry",                  // 31
    "railway",                 // 32
    "recreation_ground",       // 33
    "residential",             // 34
    "retail",                  // 35
    "village_green",           // 36
    "garden",                  // 37
    "golf_course",             // 38
    "miniature_golf",          // 39
    "park",                    // 40
    "playground",              // 41
    "bare_rock",               // 42
    "beach",                   // 43
    "grassland",               // 44
    "heath",                   // 45
    "sand",                    // 46
    "scree",                   // 47
    "scrub",                   // 48
    "shingle",                 // 49
    "bog",                     // 50
    "marsh",                   // 51
    "string_bog",              // 52
    "swamp",                   // 53
    "wet_meadow",              // 54
    "grave_yard",              // 55
    "danger_area",             // 56
    "sports_centre",           // 57
    "construction",            // 58
    "bicycle_parking",         // 59
    "college",                 // 60
    "hospital",                // 61
    "parking",                 // 62
    "prison",                  // 63
    "university",              // 64
    // Streets, with motorway_junction, bridge and the _link names
    "motorway",          // 65
    "trunk",             // 66
    "primary",           // 67
    "secondary",         // 68
    "tertiary",          // 69
    "unclassified",      // 70
    "busway",            // 71
    "bus_guideway",      // 72
    "living_street",     // 73
    "service",           // 74
    "pedestrian",        // 75
    "track",             // 76
    "footway",           // 77
    "steps",             // 78
    "path",              // 79
    "cycleway",          // 80
    "runway",            // 81
    "taxiway",           // 82
    "rail",              // 83
    "narrow_gauge",      // 84
    "light_rail",        // 85
    "subway",            // 86
    "tram",              // 87
    "funicular",         // 88
    "monorail",          // 89
    "motorway_junction", // 90
    "bridge",            // 91
    "motorway_link",     // 92
    "trunk_link",        // 93
    "primary_link",      // 94
    "secondary_link",    // 95
    "tertiary_link",     // 96
    // Transport
    "cable_car",         // 97
    "gondola",           // 98
    "goods",             // 99
    "chair_lift",        // 100
    "drag_lift",         // 101
    "t-bar",             // 102
    "j-bar",             // 103
    "platter",           // 104
    "rope_tow",          // 105
    "ferry",             // 106
    "aerialway_station", // 107
    "aerodrome",         // 108
    "helipad",           // 109
    "bus_station",       // 110
    "ferry_terminal",    // 111
    "station",           // 112
    "halt",              // 113
    "tram_stop",         // 114
    "bus_stop",          // 115
    // Place labels
    "capital",           // 116
    "state_capital",     // 117
    "city",              // 118
    "town",              // 119
    "village",           // 120
    "hamlet",            // 121
    "suburb",            // 122
    "quarter",           // 123
    "neighbourhood",     // 124
    "isolated_dwelling", // 125
    "farm",              // 126
    "island",            // 127
    "locality",          // 128
    // Shortbread 1.1 water lines
    "drain", // 129
];
const _: () = assert!(KIND_VALUES.len() <= 256, "kind value ids are u8");

/// Byte equality usable in const evaluation, where `str` `==` is not.
pub(crate) const fn const_str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// A `kind` value's id in [`KIND_VALUES`]. Every `KindId` names a table
/// entry: the only constructor searches the table and panics on a miss, and
/// the `wire_kinds!` declarations call it in `const` blocks, so a kind the
/// profile emits that the table lacks fails the build, not a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KindId(u8);

impl KindId {
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) const fn interned(kind: &str) -> Self {
        let mut i = 0;
        while i < KIND_VALUES.len() {
            if const_str_eq(KIND_VALUES[i], kind) {
                // KIND_VALUES.len() <= 256 is asserted above.
                return Self(i as u8);
            }
            i += 1;
        }
        panic!("a kind name is missing from KIND_VALUES: append it and bump CHECKPOINT_VERSION")
    }

    #[cfg(test)]
    pub(crate) fn for_test(kind: &str) -> Option<Self> {
        KIND_VALUES
            .iter()
            .position(|&v| v == kind)
            .map(|i| Self(u8::try_from(i).expect("kind ids are u8")))
    }

    /// The dictionary id written after value type 4.
    pub(crate) const fn id(self) -> u8 {
        self.0
    }

    /// The `kind` string on the wire.
    #[cfg(test)]
    pub(crate) const fn name(self) -> &'static str {
        KIND_VALUES[self.0 as usize]
    }
}

/// Append a string with the wire format's u16 byte length, truncating only at
/// a UTF-8 character boundary when the value is too long.
fn append_wire_string(buf: &mut Vec<u8>, s: &str) {
    let mut len = s.len().min(u16::MAX as usize);
    while !s.is_char_boundary(len) {
        len -= 1;
    }
    let wire_len = u16::try_from(len).expect("string length was capped to u16");
    buf.extend_from_slice(&wire_len.to_le_bytes());
    buf.extend_from_slice(&s.as_bytes()[..len]);
}

const GEOMETRY_TYPE_OFFSET: usize = size_of::<u64>();
const PART_COUNT_OFFSET: usize = 9;
const POINT_COUNT_OFFSET: usize = 13;
const FEATURE_HEADER_BYTES: usize = 17;

#[derive(Clone, Copy)]
#[repr(u8)]
enum ValueTag {
    String = 0,
    Int = 1,
    Bool = 2,
    Float = 3,
    InternedKind = 4,
}

impl ValueTag {
    fn read(byte: u8) -> Result<Self, RecordDecodeError> {
        match byte {
            x if x == Self::String as u8 => Ok(Self::String),
            x if x == Self::Int as u8 => Ok(Self::Int),
            x if x == Self::Bool as u8 => Ok(Self::Bool),
            x if x == Self::Float as u8 => Ok(Self::Float),
            x if x == Self::InternedKind as u8 => Ok(Self::InternedKind),
            other => Err(RecordDecodeError::ValueType(other)),
        }
    }

    fn permitted_for(self, key: AttrKey) -> bool {
        match (key.value_type(), self) {
            (ValueType::Str, Self::String)
            | (ValueType::Int, Self::Int)
            | (ValueType::Bool, Self::Bool)
            | (ValueType::Float, Self::Float) => true,
            (ValueType::Str, Self::InternedKind) => key == AttrKey::Kind,
            _ => false,
        }
    }
}

/// Pre-encode the attribute portion for a given zoom level into `buf`.
/// The buffer is cleared and filled with bytes that `append_feature` and
/// `encode_feature` append after the geometry.
#[hotpath::measure]
pub(crate) fn encode_attrs_bytes(buf: &mut Vec<u8>, attrs: &[shortbread::Attr<'_>], zoom: u8) {
    buf.clear();
    append_attrs_bytes(buf, attrs, zoom);
}

/// [`encode_attrs_bytes`] appending to `buf` instead of replacing it.
pub(crate) fn append_attrs_bytes(buf: &mut Vec<u8>, attrs: &[shortbread::Attr<'_>], zoom: u8) {
    let start = buf.len();
    buf.push(0);
    let mut encoded_count = 0_u8;
    for attr in attrs {
        if !attr.visible_at(zoom) {
            continue;
        }
        if encoded_count == u8::MAX {
            break;
        }
        buf.push(attr.key() as u8);
        match attr.value() {
            AttrValue::Kind(kind) => {
                buf.push(ValueTag::InternedKind as u8);
                buf.push(kind.id());
            }
            AttrValue::Str(s) => {
                buf.push(ValueTag::String as u8);
                append_wire_string(buf, s);
            }
            AttrValue::Int(i) => {
                buf.push(ValueTag::Int as u8);
                buf.extend_from_slice(&i.to_le_bytes());
            }
            AttrValue::Bool(b) => {
                buf.push(ValueTag::Bool as u8);
                buf.push(u8::from(*b));
            }
            AttrValue::Float(f) => {
                buf.push(ValueTag::Float as u8);
                buf.extend_from_slice(&f.to_le_bytes());
            }
        }
        encoded_count += 1;
    }
    buf[start] = encoded_count;
}

/// Encode one feature record with pre-encoded attribute bytes into an owned
/// box. Test-only: production emitters append into a `RecordSink` arena
/// with [`append_feature`] instead of allocating per record.
#[cfg(test)]
pub(crate) fn encode_feature(id: u64, geom: GeomView<'_>, attrs: &[u8]) -> Box<[u8]> {
    let mut buf = Vec::new();
    append_feature(&mut buf, id, geom, attrs);
    buf.into_boxed_slice()
}

pub(crate) fn append_feature(
    buf: &mut Vec<u8>,
    id: u64,
    geom: GeomView<'_>,
    attrs: &[u8],
) -> std::ops::Range<usize> {
    let start = buf.len();
    let parts = geom.raw_parts();
    let points = geom.raw_points();
    buf.reserve(FEATURE_HEADER_BYTES + size_of_val(parts) + size_of_val(points) + attrs.len());
    buf.extend_from_slice(&id.to_le_bytes());
    buf.push(geom.kind() as u8);
    buf.extend_from_slice(
        &u32::try_from(parts.len())
            .expect("part count fits u32")
            .to_le_bytes(),
    );
    buf.extend_from_slice(
        &u32::try_from(points.len())
            .expect("point count fits u32")
            .to_le_bytes(),
    );
    buf.extend_from_slice(parts.as_flattened());
    buf.extend_from_slice(points.as_flattened());
    buf.extend_from_slice(attrs);
    debug_assert!(FeatureRecord::read(&buf[start..]).is_ok());
    start..buf.len()
}

#[cfg(test)]
pub(crate) fn encode_feature_data_with_attrs(
    id: u64,
    kind: GeomType,
    words: &[u32],
    attrs: &[u8],
) -> Box<[u8]> {
    encode_feature(
        id,
        crate::test_support::typed_geometry(kind, words).view(),
        attrs,
    )
}

/// Test spelling: attributes as `(key name, value, from_zoom)`, checked
/// against the key schema by `Attr::for_test`.
#[cfg(test)]
pub(crate) fn encode_feature_data(
    osm_id: u64,
    geom_type: GeomType,
    geom_cmds: &[u32],
    attrs: &[(&str, AttrValue, u8)],
    zoom: u8,
) -> Box<[u8]> {
    let attrs: Vec<shortbread::Attr> = attrs
        .iter()
        .map(|(key, value, from_zoom)| shortbread::Attr::for_test(key, value.clone(), *from_zoom))
        .collect();
    let mut attrs_bytes = Vec::with_capacity(64);
    encode_attrs_bytes(&mut attrs_bytes, &attrs, zoom);
    encode_feature(
        osm_id,
        crate::test_support::typed_geometry(geom_type, geom_cmds).view(),
        &attrs_bytes,
    )
}

/// A sort record whose bytes do not match the layout above.
///
/// Records are encoded by this pipeline but reach the decoder as bytes read
/// back from chunk files, so a malformed one is persisted state that differs
/// from what was written - a code bug or a damaged chunk, which the bytes
/// alone cannot tell apart. The run therefore fails unclassified. This
/// validates the geometry structure and the attributes before sorting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordDecodeError {
    /// The record ended before the field starting at `at` was complete.
    Truncated {
        at: usize,
    },
    /// A geometry type byte other than 1, 2 or 3.
    GeomType(u8),
    Geometry(GeomError),
    /// An attribute key id past the key table.
    KeyId(u8),
    /// An attribute value type byte other than 0 to 4.
    ValueType(u8),
    /// A value type the key's declared type does not permit.
    KeyValueType {
        key: AttrKey,
        value_type: u8,
    },
    /// An interned kind value id past the kind table.
    KindValue(u8),
    /// A bool byte other than 0 or 1.
    Bool(u8),
    /// A string value that is not UTF-8.
    Utf8 {
        at: usize,
    },
    /// Bytes left over after the declared attributes.
    TrailingBytes {
        consumed: usize,
        len: usize,
    },
}

impl std::fmt::Display for RecordDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { at } => write!(f, "sort record truncated at byte {at}"),
            Self::GeomType(b) => write!(f, "sort record geometry type {b} is not 1, 2 or 3"),
            Self::Geometry(err) => write!(f, "invalid sort record geometry: {err:?}"),
            Self::KeyId(id) => write!(f, "sort record attribute key id {id} is unknown"),
            Self::ValueType(t) => write!(f, "sort record attribute value type {t} is unknown"),
            Self::KeyValueType { key, value_type } => write!(
                f,
                "sort record attribute {} carries value type {value_type}, but the key is declared {:?}",
                key.name(),
                key.value_type()
            ),
            Self::KindValue(id) => write!(f, "sort record kind value id {id} is unknown"),
            Self::Bool(b) => write!(f, "sort record bool byte {b} is not 0 or 1"),
            Self::Utf8 { at } => write!(f, "sort record string at byte {at} is not UTF-8"),
            Self::TrailingBytes { consumed, len } => write!(
                f,
                "sort record carries {} bytes after its attributes ({consumed} of {len})",
                len - consumed
            ),
        }
    }
}

impl std::error::Error for RecordDecodeError {}

/// A sort record borrowing its typed geometry and attributes.
#[derive(Debug)]
pub(crate) struct FeatureRecord<'a> {
    pub(crate) id: u64,
    pub(crate) geom: GeomView<'a>,
    pub(crate) attrs: RecordAttrs<'a>,
}

fn wire_count(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        data[offset..offset + 4]
            .try_into()
            .expect("four count bytes"),
    )
}

impl<'a> FeatureRecord<'a> {
    pub(crate) fn read(data: &'a [u8]) -> Result<Self, RecordDecodeError> {
        let record = Self::read_inner(data, false)?;
        record.attrs.try_for_each(|_, _| {})?;
        Ok(record)
    }

    pub(crate) fn read_admitted(data: &'a [u8]) -> Result<Self, RecordDecodeError> {
        Self::read_inner(data, true)
    }

    fn read_inner(data: &'a [u8], admitted: bool) -> Result<Self, RecordDecodeError> {
        let (header, body) = data
            .split_at_checked(FEATURE_HEADER_BYTES)
            .ok_or(RecordDecodeError::Truncated { at: 0 })?;
        let id = u64::from_le_bytes(
            *header
                .first_chunk()
                .ok_or(RecordDecodeError::Truncated { at: 0 })?,
        );
        let kind = match header[GEOMETRY_TYPE_OFFSET] {
            1 => GeomKind::Point,
            2 => GeomKind::Line,
            3 => GeomKind::Polygon,
            other => return Err(RecordDecodeError::GeomType(other)),
        };
        let split = |bytes: &'a [u8], count: u32, width: usize| {
            (count as usize)
                .checked_mul(width)
                .and_then(|len| bytes.split_at_checked(len))
                .ok_or(RecordDecodeError::Truncated {
                    at: data.len() - bytes.len(),
                })
        };
        let (parts, rest) = split(body, wire_count(header, PART_COUNT_OFFSET), 4)?;
        let (points, attrs) = split(rest, wire_count(header, POINT_COUNT_OFFSET), 8)?;
        let (parts, points) = (parts.as_chunks().0, points.as_chunks().0);
        let geom = if admitted {
            GeomView::parse_admitted(kind, parts, points)
        } else {
            GeomView::parse(kind, parts, points)
        }
        .map_err(RecordDecodeError::Geometry)?;
        let (&count, _) = attrs
            .split_first()
            .ok_or(RecordDecodeError::Truncated { at: data.len() })?;
        Ok(Self {
            id,
            geom,
            attrs: RecordAttrs {
                data,
                pos: data.len() - attrs.len() + 1,
                count: usize::from(count),
            },
        })
    }
}

/// The logical tie order of two records with equal sort keys: id as its
/// little-endian bytes (the preserved cross-feature paint order), kind,
/// part count numerically, part words as `u32`, points as signed `(x, y)`,
/// then attribute bytes. Both records must have passed `FeatureRecord::read`;
/// offsets past the header are not rechecked. Equal implies byte-identical.
pub(crate) fn compare_features<'a>(a: &'a [u8], b: &'a [u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let order = a[..=GEOMETRY_TYPE_OFFSET].cmp(&b[..=GEOMETRY_TYPE_OFFSET]);
    if order != Ordering::Equal {
        return order;
    }
    let a_count = wire_count(a, PART_COUNT_OFFSET);
    let order = a_count.cmp(&wire_count(b, PART_COUNT_OFFSET));
    if order != Ordering::Equal {
        return order;
    }
    let part_end = FEATURE_HEADER_BYTES + a_count as usize * 4;
    let order = a[FEATURE_HEADER_BYTES..part_end]
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
        .cmp(
            b[FEATURE_HEADER_BYTES..part_end]
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes),
        );
    if order != Ordering::Equal {
        return order;
    }
    // Equal descriptors consume equal point counts.
    let point_end = part_end + wire_count(a, POINT_COUNT_OFFSET) as usize * 8;
    let coords = |bytes: &'a [u8]| {
        bytes[part_end..point_end]
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(i32::from_le_bytes)
    };
    coords(a)
        .cmp(coords(b))
        .then_with(|| a[point_end..].cmp(&b[point_end..]))
}

pub(crate) enum RecordValue<'a> {
    String(&'a str),
    Int(i64),
    Bool(bool),
    Float(f64),
}

/// Attribute cursor with positions relative to the start of the record.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecordAttrs<'a> {
    data: &'a [u8],
    pos: usize,
    count: usize,
}

impl<'a> RecordAttrs<'a> {
    pub(crate) fn bytes(self) -> &'a [u8] {
        &self.data[self.pos - 1..]
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// Visit attributes in wire order and require the record to end there.
    /// A visitor may have seen a valid prefix when an error is returned.
    #[inline]
    pub(crate) fn try_for_each(
        mut self,
        mut visit: impl FnMut(AttrKey, RecordValue<'a>),
    ) -> Result<(), RecordDecodeError> {
        for _ in 0..self.count {
            let (key, value) = self.read_attr()?;
            visit(key, value);
        }
        if self.pos != self.data.len() {
            return Err(RecordDecodeError::TrailingBytes {
                consumed: self.pos,
                len: self.data.len(),
            });
        }
        Ok(())
    }

    #[inline]
    fn read_attr(&mut self) -> Result<(AttrKey, RecordValue<'a>), RecordDecodeError> {
        let [key_id, tag_byte] = *self.take::<2>()?;
        let key = AttrKey::from_id(key_id).ok_or(RecordDecodeError::KeyId(key_id))?;
        let tag = ValueTag::read(tag_byte)?;
        if !tag.permitted_for(key) {
            return Err(RecordDecodeError::KeyValueType {
                key,
                value_type: tag_byte,
            });
        }

        let value = match tag {
            ValueTag::String => {
                let len = usize::from(u16::from_le_bytes(*self.take::<{ size_of::<u16>() }>()?));
                let at = self.pos;
                let end = at + len;
                let bytes = self
                    .data
                    .get(at..end)
                    .ok_or(RecordDecodeError::Truncated { at })?;
                let value =
                    std::str::from_utf8(bytes).map_err(|_| RecordDecodeError::Utf8 { at })?;
                self.pos = end;
                RecordValue::String(value)
            }
            ValueTag::Int => RecordValue::Int(i64::from_le_bytes(*self.take()?)),
            ValueTag::Bool => match *self.take::<1>()? {
                [0] => RecordValue::Bool(false),
                [1] => RecordValue::Bool(true),
                [other] => return Err(RecordDecodeError::Bool(other)),
            },
            ValueTag::Float => RecordValue::Float(f64::from_le_bytes(*self.take()?)),
            ValueTag::InternedKind => {
                let [id] = *self.take::<1>()?;
                let value = *KIND_VALUES
                    .get(usize::from(id))
                    .ok_or(RecordDecodeError::KindValue(id))?;
                RecordValue::String(value)
            }
        };
        Ok((key, value))
    }

    #[inline]
    fn take<const N: usize>(&mut self) -> Result<&'a [u8; N], RecordDecodeError> {
        let at = self.pos;
        let bytes = self
            .data
            .get(at..)
            .and_then(<[u8]>::first_chunk::<N>)
            .ok_or(RecordDecodeError::Truncated { at })?;
        self.pos += N;
        Ok(bytes)
    }
}

// Fixture builders in pipeline and ocean tests use the assembly path.
#[cfg(test)]
pub(crate) fn add_feature_to_layer(
    layer: &mut crate::tile_model::FixtureLayer,
    data: &[u8],
) -> Result<(), RecordDecodeError> {
    let record = FeatureRecord::read(data)?;
    let mut tags = Vec::with_capacity(record.attrs.count());
    record.attrs.try_for_each(|key, value| {
        use crate::tile_model::Value;
        let vi = match value {
            RecordValue::String(s) => layer.intern_string_value(s),
            RecordValue::Int(i) => layer.intern_value(Value::Int(i)),
            RecordValue::Bool(b) => layer.intern_value(Value::Bool(b)),
            RecordValue::Float(f) => layer.intern_value(Value::Double(f)),
        };
        tags.push((layer.intern_key(key.name()), vi));
    })?;
    layer.add_feature(crate::tile_model::FixtureFeature {
        id: Some(record.id),
        geom_type: match record.geom.kind() {
            GeomKind::Point => GeomType::Point,
            GeomKind::Line => GeomType::LineString,
            GeomKind::Polygon => GeomType::Polygon,
        },
        geometry: crate::mvt::view_words(record.geom),
        tags,
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::shortbread::AttrValue;
    use crate::tile_model::{FixtureLayer, Value};
    use std::borrow::Cow;
    use std::collections::BTreeMap;

    type TestAttr = (&'static str, AttrValue<'static>, u8);

    fn schema_attrs(attrs: &[TestAttr]) -> Vec<shortbread::Attr<'static>> {
        attrs
            .iter()
            .map(|(key, value, zoom)| shortbread::Attr::for_test(key, value.clone(), *zoom))
            .collect()
    }

    #[test]
    fn borrowed_record_roundtrips_wire_values() {
        let types = [GeomType::Point, GeomType::LineString, GeomType::Polygon];
        let float_bits = [
            0,
            (-0.0_f64).to_bits(),
            1234.5_f64.to_bits(),
            0x7ff8_0000_0000_0001,
        ];
        for case in 0_u16..64 {
            let index = usize::from(case);
            let geom_type = types[index % types.len()];
            let geom: &[u32] = match geom_type {
                GeomType::Point => &[9, 2, 4],
                GeomType::LineString => &[9, 2, 2, 10, 2, 2],
                GeomType::Polygon => &[9, 0, 0, 18, 8, 0, 7, 8, 15],
            };
            let id = u64::MAX - u64::from(case);
            let name = format!("Rue de l'\u{e9}glise {case}");
            let level = i64::MIN + i64::from(case);
            let bridge = case.is_multiple_of(2);
            let bits = float_bits[(index / 2) % float_bits.len()];
            let encoded = encode_feature_data(
                id,
                geom_type,
                geom,
                &[
                    ("name", AttrValue::Str(Cow::Owned(name.clone())), 0),
                    ("admin_level", AttrValue::Int(level), 0),
                    ("bridge", AttrValue::Bool(bridge), 0),
                    ("way_area", AttrValue::Float(f64::from_bits(bits)), 0),
                    ("kind", AttrValue::Str(Cow::Borrowed("town")), 0),
                ],
                14,
            );
            let record = FeatureRecord::read(&encoded).expect("read record header and geometry");
            assert_eq!(record.id, id);
            assert_eq!(record.geom.kind() as u8, geom_type as u8);
            assert_eq!(crate::mvt::view_words(record.geom), geom);

            let mut attrs = Vec::new();
            record
                .attrs
                .try_for_each(|key, value| attrs.push((key, value)))
                .expect("read attributes");
            assert!(matches!(
                attrs.as_slice(),
                [
                    (AttrKey::Name, RecordValue::String(decoded_name)),
                    (AttrKey::AdminLevel, RecordValue::Int(decoded_level)),
                    (AttrKey::Bridge, RecordValue::Bool(decoded_bridge)),
                    (AttrKey::WayArea, RecordValue::Float(decoded_area)),
                    (AttrKey::Kind, RecordValue::String("town")),
                ] if *decoded_name == name.as_str()
                    && *decoded_level == level
                    && *decoded_bridge == bridge
                    && decoded_area.to_bits() == bits
            ));
        }
    }

    #[test]
    fn decoder_checks_value_types_against_the_key_schema() {
        // Calibrated both ways: a well-typed record decodes, a raw kind
        // string still decodes, and a value type the key does not declare
        // is refused before its payload is read.
        let good = encode_feature_data(
            1,
            GeomType::Point,
            &[9, 2, 4],
            &[("admin_level", AttrValue::Int(2), 0)],
            14,
        );
        add_feature_to_layer(&mut FixtureLayer::new("t"), &good).unwrap();
        let attrs_at = FEATURE_HEADER_BYTES + 12 + 1;
        assert_eq!(good[attrs_at], AttrKey::AdminLevel as u8);

        let mut raw_kind = good[..attrs_at].to_vec();
        raw_kind.extend_from_slice(&[AttrKey::Kind as u8, ValueTag::String as u8, 4, 0]);
        raw_kind.extend_from_slice(b"town");
        let mut layer = FixtureLayer::new("t");
        add_feature_to_layer(&mut layer, &raw_kind).unwrap();
        let (_, v) = layer.test_feature(0).tags[0];
        assert_eq!(*layer.test_value(v), Value::String("town".to_string()));

        let mut string_level = good[..attrs_at].to_vec();
        string_level.extend_from_slice(&[
            AttrKey::AdminLevel as u8,
            ValueTag::String as u8,
            1,
            0,
            b'2',
        ]);
        assert_eq!(
            add_feature_to_layer(&mut FixtureLayer::new("t"), &string_level),
            Err(RecordDecodeError::KeyValueType {
                key: AttrKey::AdminLevel,
                value_type: ValueTag::String as u8,
            })
        );
        let mut interned_name = good[..attrs_at].to_vec();
        interned_name.extend_from_slice(&[AttrKey::Name as u8, ValueTag::InternedKind as u8, 0]);
        assert!(matches!(
            add_feature_to_layer(&mut FixtureLayer::new("t"), &interned_name),
            Err(RecordDecodeError::KeyValueType { .. })
        ));
        let mut unknown_type = good[..attrs_at].to_vec();
        unknown_type.extend_from_slice(&[AttrKey::Name as u8, 9]);
        assert_eq!(
            add_feature_to_layer(&mut FixtureLayer::new("t"), &unknown_type),
            Err(RecordDecodeError::ValueType(9))
        );
    }

    #[test]
    fn malformed_records_are_rejected_not_dropped() {
        let attrs = [
            ("name", AttrValue::Str(Cow::Borrowed("x")), 0),
            ("bridge", AttrValue::Bool(true), 0),
        ];
        let good = encode_feature_data(9, GeomType::Point, &[9, 2, 4], &attrs, 14);
        add_feature_to_layer(&mut FixtureLayer::new("t"), &good).unwrap();
        let decode = |data: &[u8]| add_feature_to_layer(&mut FixtureLayer::new("t"), data);

        // Calibrated both ways: the good record decodes above, and each
        // corruption below is one the old decoder accepted or dropped silently.
        let mut trailing = good.to_vec();
        trailing.push(0);
        assert!(matches!(
            decode(&trailing),
            Err(RecordDecodeError::TrailingBytes { .. })
        ));
        assert!(matches!(
            decode(&good[..good.len() - 1]),
            Err(RecordDecodeError::Truncated { .. })
        ));
        let mut bad_bool = good.to_vec();
        *bad_bool.last_mut().unwrap() = 2;
        assert_eq!(decode(&bad_bool), Err(RecordDecodeError::Bool(2)));
        let mut bad_geom = good.to_vec();
        bad_geom[GEOMETRY_TYPE_OFFSET] = 7;
        assert_eq!(decode(&bad_geom), Err(RecordDecodeError::GeomType(7)));
        // String "x" sits after the 17-byte header, 12 geometry bytes, the
        // attr count, key id, value type and the u16 length.
        let mut bad_utf8 = good.to_vec();
        let at = FEATURE_HEADER_BYTES + 12 + 1 + 2 + size_of::<u16>();
        assert_eq!(bad_utf8[at], b'x');
        bad_utf8[at] = 0xFF;
        assert_eq!(decode(&bad_utf8), Err(RecordDecodeError::Utf8 { at }));
    }

    #[test]
    fn kind_values_are_unique() {
        for (i, a) in KIND_VALUES.iter().enumerate() {
            assert!(
                !KIND_VALUES[i + 1..].contains(a),
                "kind value {a:?} appears twice"
            );
        }
    }

    fn feature_tag_map(layer: &FixtureLayer, feature_idx: usize) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        let f = layer.test_feature(feature_idx);
        for (k, v) in &f.tags {
            out.insert(layer.test_key(*k).to_string(), layer.test_value(*v).clone());
        }
        out
    }

    /// Test 1: Full roundtrip - encode a feature with all 4 attribute types,
    /// decode it via `add_feature_to_layer`, and verify every field matches.
    #[test]
    fn roundtrip_mixed_attribute_types() {
        let osm_id: u64 = 123_456_789;
        let geom_type = GeomType::LineString;
        // MoveTo(1,1) + LineTo(2,2): command(1,1)=9, zigzag(1)=2, zigzag(1)=2, command(2,1)=10, zigzag(1)=2, zigzag(1)=2
        let geom_cmds: Vec<u32> = vec![9, 2, 2, 10, 2, 2];

        let attrs: Vec<TestAttr> = vec![
            ("name", AttrValue::Str(Cow::Borrowed("Main Street")), 0),
            ("admin_level", AttrValue::Int(4), 0),
            ("bridge", AttrValue::Bool(true), 0),
            ("way_area", AttrValue::Float(1234.5), 0),
        ];

        let encoded = encode_feature_data(osm_id, geom_type, &geom_cmds, &attrs, 14);

        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        // Exactly 1 feature
        assert_eq!(layer.test_feature_count(), 1);

        let f = layer.test_feature(0);

        // osm_id roundtrips
        assert_eq!(f.id, Some(osm_id));

        // geom_type roundtrips
        assert_eq!(f.geom_type, geom_type);

        // Re-encoding the borrowed typed geometry preserves its coordinates.
        assert_eq!(f.geometry, geom_cmds);

        // 4 attributes
        assert_eq!(f.tags.len(), 4);

        // Check each key-value pair
        let (k0, v0) = f.tags[0];
        assert_eq!(layer.test_key(k0), "name");
        assert_eq!(
            *layer.test_value(v0),
            Value::String("Main Street".to_string())
        );

        let (k1, v1) = f.tags[1];
        assert_eq!(layer.test_key(k1), "admin_level");
        assert_eq!(*layer.test_value(v1), Value::Int(4));

        let (k2, v2) = f.tags[2];
        assert_eq!(layer.test_key(k2), "bridge");
        assert_eq!(*layer.test_value(v2), Value::Bool(true));

        let (k3, v3) = f.tags[3];
        assert_eq!(layer.test_key(k3), "way_area");
        assert_eq!(*layer.test_value(v3), Value::Double(1234.5));
    }

    /// Test 2: Zoom-dependent attribute filtering - attrs with attr_zoom > current zoom
    /// must be excluded from the encoded output.
    #[test]
    fn zoom_dependent_attribute_filtering() {
        let osm_id: u64 = 42;
        let geom_type = GeomType::Point;
        let geom_cmds: Vec<u32> = vec![9, 10, 20]; // MoveTo(5, 10)

        let attrs: Vec<TestAttr> = vec![
            // attr_zoom=0 -> always emit
            ("kind", AttrValue::Str(Cow::Borrowed("city")), 0),
            // attr_zoom=0 -> always emit
            ("bridge", AttrValue::Bool(false), 0),
            // attr_zoom=12 -> only at zoom >= 12
            ("tunnel", AttrValue::Bool(true), 12),
            // attr_zoom=12 -> only at zoom >= 12
            ("surface", AttrValue::Str(Cow::Borrowed("asphalt")), 12),
        ];

        // Encode at zoom=10: only attr_zoom <= 10 should survive
        let encoded = encode_feature_data(osm_id, geom_type, &geom_cmds, &attrs, 10);

        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        assert_eq!(layer.test_feature_count(), 1);
        let f = layer.test_feature(0);

        // Only 2 attrs should be present (the zoom=0 ones)
        assert_eq!(f.tags.len(), 2);

        let (k0, v0) = f.tags[0];
        assert_eq!(layer.test_key(k0), "kind");
        assert_eq!(*layer.test_value(v0), Value::String("city".to_string()));

        let (k1, v1) = f.tags[1];
        assert_eq!(layer.test_key(k1), "bridge");
        assert_eq!(*layer.test_value(v1), Value::Bool(false));

        // Now encode at zoom=12: all 4 attrs should be present
        let encoded_z12 = encode_feature_data(osm_id, geom_type, &geom_cmds, &attrs, 12);

        let mut layer2 = FixtureLayer::new("test2");
        add_feature_to_layer(&mut layer2, &encoded_z12).unwrap();

        let f2 = layer2.test_feature(0);
        assert_eq!(f2.tags.len(), 4);

        let (k2, v2) = f2.tags[2];
        assert_eq!(layer2.test_key(k2), "tunnel");
        assert_eq!(*layer2.test_value(v2), Value::Bool(true));

        let (k3, v3) = f2.tags[3];
        assert_eq!(layer2.test_key(k3), "surface");
        assert_eq!(*layer2.test_value(v3), Value::String("asphalt".to_string()));
    }

    /// Test 3: Interned kind value roundtrip - "kind" attributes with values in
    /// KIND_VALUES should be encoded as type 4 (interned ID) and decoded back
    /// to the original string.
    #[test]
    fn interned_kind_value_roundtrip() {
        let osm_id: u64 = 100;
        let geom_type = GeomType::Polygon;
        let geom_cmds: Vec<u32> = vec![9, 0, 0, 26, 20, 0, 0, 20, 19, 0, 15];

        // Use a known interned kind value
        let attrs: Vec<TestAttr> = vec![("kind", AttrValue::Str(Cow::Borrowed("residential")), 0)];

        let encoded = encode_feature_data(osm_id, geom_type, &geom_cmds, &attrs, 14);

        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        assert_eq!(layer.test_feature_count(), 1);
        let f = layer.test_feature(0);
        assert_eq!(f.tags.len(), 1);

        let (k0, v0) = f.tags[0];
        assert_eq!(layer.test_key(k0), "kind");
        assert_eq!(
            *layer.test_value(v0),
            Value::String("residential".to_string())
        );
    }

    /// Test 4: Multiple interned kind values from different categories roundtrip.
    #[test]
    fn interned_kind_values_multiple_categories() {
        let geom_cmds: Vec<u32> = vec![9, 10, 20];

        // Test values from different KIND_VALUES categories
        let test_kinds = ["water", "forest", "motorway", "park", "river"];

        for kind in test_kinds {
            let attrs: Vec<TestAttr> = vec![("kind", AttrValue::Str(Cow::Borrowed(kind)), 0)];

            let encoded = encode_feature_data(1, GeomType::Point, &geom_cmds, &attrs, 14);

            let mut layer = FixtureLayer::new("test");
            add_feature_to_layer(&mut layer, &encoded).unwrap();

            let f = layer.test_feature(0);
            let (_, v0) = f.tags[0];
            assert_eq!(
                *layer.test_value(v0),
                Value::String(kind.to_string()),
                "kind={kind} should roundtrip through interned encoding"
            );
        }
    }

    /// Test 6: Attributes appear exactly at their minzoom boundary (no early leak).
    #[test]
    fn minzoom_boundary_mixed_types() {
        let osm_id: u64 = 999;
        let geom_type = GeomType::Point;
        let geom_cmds: Vec<u32> = vec![9, 10, 20];

        let attrs: Vec<TestAttr> = vec![
            ("kind", AttrValue::Str(Cow::Borrowed("city")), 0),
            ("bridge", AttrValue::Bool(true), 5),
            ("admin_level", AttrValue::Int(6), 10),
            ("way_area", AttrValue::Float(42.0), 10),
        ];

        // Below boundary: only min_zoom <= 9 attrs survive.
        let encoded_z9 = encode_feature_data(osm_id, geom_type, &geom_cmds, &attrs, 9);
        let mut layer_z9 = FixtureLayer::new("z9");
        add_feature_to_layer(&mut layer_z9, &encoded_z9).unwrap();
        let z9_tags = feature_tag_map(&layer_z9, 0);
        assert_eq!(z9_tags.len(), 2, "z9 must not include min_zoom=10 attrs");
        assert_eq!(
            z9_tags.get("kind"),
            Some(&Value::String("city".to_string()))
        );
        assert_eq!(z9_tags.get("bridge"), Some(&Value::Bool(true)));
        assert!(!z9_tags.contains_key("admin_level"));
        assert!(!z9_tags.contains_key("way_area"));

        // At boundary: min_zoom=10 attrs appear.
        let encoded_z10 = encode_feature_data(osm_id, geom_type, &geom_cmds, &attrs, 10);
        let mut layer_z10 = FixtureLayer::new("z10");
        add_feature_to_layer(&mut layer_z10, &encoded_z10).unwrap();
        let z10_tags = feature_tag_map(&layer_z10, 0);
        assert_eq!(z10_tags.len(), 4, "z10 should include all attrs");
        assert_eq!(
            z10_tags.get("kind"),
            Some(&Value::String("city".to_string()))
        );
        assert_eq!(z10_tags.get("bridge"), Some(&Value::Bool(true)));
        assert_eq!(z10_tags.get("admin_level"), Some(&Value::Int(6)));
        assert_eq!(z10_tags.get("way_area"), Some(&Value::Double(42.0)));
    }

    /// Test 7: Filtered attributes do not leak when the first attr in input is gated out.
    #[test]
    fn minzoom_filtering_leading_attr_gated_out() {
        let attrs: Vec<TestAttr> = vec![
            ("surface", AttrValue::Str(Cow::Borrowed("asphalt")), 12),
            ("kind", AttrValue::Str(Cow::Borrowed("city")), 0),
            ("bridge", AttrValue::Bool(false), 0),
        ];
        let geom_cmds: Vec<u32> = vec![9, 10, 20];

        let encoded = encode_feature_data(1, GeomType::Point, &geom_cmds, &attrs, 11);
        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        let tags = feature_tag_map(&layer, 0);
        assert_eq!(tags.len(), 2, "gated leading attr should be excluded");
        assert_eq!(tags.get("kind"), Some(&Value::String("city".to_string())));
        assert_eq!(tags.get("bridge"), Some(&Value::Bool(false)));
        assert!(!tags.contains_key("surface"));
    }

    /// Test 8: Pre-encoded attrs path preserves minzoom filtering semantics.
    #[test]
    fn preencoded_attrs_respect_minzoom() {
        let attrs: Vec<TestAttr> = vec![
            ("kind", AttrValue::Str(Cow::Borrowed("city")), 0),
            ("tunnel", AttrValue::Bool(true), 12),
        ];
        let geom_cmds: Vec<u32> = vec![9, 10, 20];

        let mut attrs_bytes = Vec::new();
        encode_attrs_bytes(&mut attrs_bytes, &schema_attrs(&attrs), 11);
        let encoded = encode_feature_data_with_attrs(7, GeomType::Point, &geom_cmds, &attrs_bytes);

        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();
        let f = layer.test_feature(0);
        assert_eq!(f.tags.len(), 1);
        assert_eq!(layer.test_key(f.tags[0].0), "kind");
    }

    /// Test 9: If all attrs are above zoom, encoded attr section must be empty.
    #[test]
    fn minzoom_filtering_all_attrs_gated_out() {
        let attrs: Vec<TestAttr> = vec![
            ("kind", AttrValue::Str(Cow::Borrowed("city")), 5),
            ("bridge", AttrValue::Bool(true), 5),
        ];
        let geom_cmds: Vec<u32> = vec![9, 10, 20];

        let encoded = encode_feature_data(42, GeomType::Point, &geom_cmds, &attrs, 4);
        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        let f = layer.test_feature(0);
        assert_eq!(
            f.tags.len(),
            0,
            "z4 should include no attrs when all min_zoom=5"
        );
    }

    /// Test 10: Attr count byte is capped at u8::MAX for very large attr lists.
    #[test]
    fn attrs_count_is_capped_to_u8_max() {
        let geom_cmds: Vec<u32> = vec![9, 10, 20];
        let attrs: Vec<TestAttr> = (0..300)
            .map(|_| ("kind", AttrValue::Str(Cow::Borrowed("city")), 0))
            .collect();

        let encoded = encode_feature_data(7, GeomType::Point, &geom_cmds, &attrs, 14);
        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        let f = layer.test_feature(0);
        assert_eq!(f.tags.len(), 255, "attrs must be capped to u8::MAX entries");
    }

    #[test]
    fn attrs_cap_boundaries_remain_decodeable_with_mixed_values() {
        let geom_cmds: Vec<u32> = vec![9, 10, 20];
        let attrs: Vec<TestAttr> = (0..300)
            .map(|i| {
                if i < 255 {
                    ("bridge", AttrValue::Bool(false), 0)
                } else {
                    ("bridge", AttrValue::Bool(true), 0)
                }
            })
            .collect();

        let mut attrs_bytes = Vec::new();
        encode_attrs_bytes(&mut attrs_bytes, &schema_attrs(&attrs), 14);
        assert_eq!(attrs_bytes[0], u8::MAX);
        assert_eq!(attrs_bytes.len(), 1 + usize::from(u8::MAX) * 3);

        let encoded = encode_feature_data(77, GeomType::Point, &geom_cmds, &attrs, 14);
        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        let f = layer.test_feature(0);
        assert_eq!(f.tags.len(), 255);
        for (_, v) in &f.tags {
            assert_eq!(*layer.test_value(*v), Value::Bool(false));
        }
    }

    #[test]
    fn attrs_cap_and_minzoom_interaction_keeps_expected_prefix() {
        let geom_cmds: Vec<u32> = vec![9, 10, 20];
        let mut attrs: Vec<TestAttr> = Vec::new();

        // 220 base attrs always present.
        for _ in 0..220 {
            attrs.push(("kind", AttrValue::Str(Cow::Borrowed("city")), 0));
        }
        // 120 attrs gated to z12.
        for _ in 0..120 {
            attrs.push(("name", AttrValue::Str(Cow::Borrowed("late")), 12));
        }

        // At z11, gated attrs are excluded and no cap is hit.
        let encoded_z11 = encode_feature_data(10, GeomType::Point, &geom_cmds, &attrs, 11);
        let mut layer_z11 = FixtureLayer::new("z11");
        add_feature_to_layer(&mut layer_z11, &encoded_z11).unwrap();
        let f11 = layer_z11.test_feature(0);
        assert_eq!(f11.tags.len(), 220);
        for (k, _) in &f11.tags {
            assert_eq!(layer_z11.test_key(*k), "kind");
        }

        // At z12, both groups are eligible but capped at 255 total entries.
        let encoded_z12 = encode_feature_data(11, GeomType::Point, &geom_cmds, &attrs, 12);
        let mut layer_z12 = FixtureLayer::new("z12");
        add_feature_to_layer(&mut layer_z12, &encoded_z12).unwrap();
        let f12 = layer_z12.test_feature(0);
        assert_eq!(f12.tags.len(), 255);
        let kind_count = f12
            .tags
            .iter()
            .filter(|(k, _)| layer_z12.test_key(*k) == "kind")
            .count();
        let name_count = f12
            .tags
            .iter()
            .filter(|(k, _)| layer_z12.test_key(*k) == "name")
            .count();
        assert_eq!(kind_count, 220);
        assert_eq!(name_count, 35);
    }

    #[test]
    fn overlong_raw_string_truncates_at_a_utf8_boundary() {
        let expected = "x".repeat(u16::MAX as usize - 2);
        let value = format!("{expected}\u{20ac}");
        let attrs: Vec<TestAttr> = vec![("name", AttrValue::Str(Cow::Owned(value)), 0)];
        let geom_cmds: Vec<u32> = vec![9, 10, 20];

        let encoded = encode_feature_data(1, GeomType::Point, &geom_cmds, &attrs, 14);
        let mut layer = FixtureLayer::new("test");
        add_feature_to_layer(&mut layer, &encoded).unwrap();

        let (_, value_idx) = layer.test_feature(0).tags[0];
        assert_eq!(
            *layer.test_value(value_idx),
            Value::String(expected),
            "the truncated value should retain its valid UTF-8 prefix"
        );
    }
}
