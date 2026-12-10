use super::tags::{Tags, k};
use smallvec::SmallVec;
use std::borrow::Cow;

pub(super) mod sealed {
    pub(crate) trait Sealed {}
}

/// A `kind` value declared by `wire_kinds!`. The typed attribute constructor
/// takes one of these, and the profile's tag rows store their interned IDs.
pub(crate) trait WireKind: sealed::Sealed + Copy {
    fn kind_id(self) -> crate::wire_format::KindId;
}

/// The value type a key declares. Interned kinds are `Str`: the dictionary
/// is a sort-record encoding, and every consumer sees a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueType {
    Str,
    Int,
    Bool,
    Float,
}

/// Declares the attribute key schema once: each key's wire id (its
/// discriminant in every generated enum), output name and value type. The
/// typed key enums are what the `attr_*` constructors take, so a value of the
/// wrong type for its key, or a `kind` built from a string, does not compile.
/// `AttrKey` is the union. Ids land in sort-record bytes, which tie-break
/// equal sort keys: append new keys, never renumber, and moving an id moves
/// `CHECKPOINT_VERSION`.
macro_rules! attr_keys {
    (
        kind: $kind:ident = $kind_id:literal, $kind_name:literal;
        $($group:ident => $vt:ident { $($v:ident = $id:literal, $name:literal;)+ })+
    ) => {
        /// Every attribute key the profile emits.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub(crate) enum AttrKey {
            $kind = $kind_id,
            $($($v = $id,)+)+
        }

        $(
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            #[repr(u8)]
            pub(crate) enum $group {
                $($v = $id,)+
            }

            impl From<$group> for AttrKey {
                fn from(key: $group) -> Self {
                    match key {
                        $($group::$v => Self::$v,)+
                    }
                }
            }

            impl $group {
                /// The key's output name.
                #[allow(dead_code)]
                pub(crate) fn name(self) -> &'static str {
                    AttrKey::from(self).name()
                }
            }
        )+

        impl AttrKey {
            pub(crate) const ALL: [Self; [$kind_name, $($($name,)+)+].len()] =
                [Self::$kind, $($(Self::$v,)+)+];

            pub(crate) const ALPHABETICAL: [Self; Self::ALL.len()] = {
                let mut keys = Self::ALL;
                let mut index = 1;
                while index < keys.len() {
                    let mut at = index;
                    while at > 0 && name_before(keys[at].name(), keys[at - 1].name()) {
                        keys.swap(at, at - 1);
                        at -= 1;
                    }
                    index += 1;
                }
                keys
            };

            pub(crate) const fn name(self) -> &'static str {
                match self {
                    Self::$kind => $kind_name,
                    $($(Self::$v => $name,)+)+
                }
            }

            pub(crate) const fn value_type(self) -> ValueType {
                match self {
                    Self::$kind => ValueType::Str,
                    $($(Self::$v => ValueType::$vt,)+)+
                }
            }

            pub(crate) const fn from_id(id: u8) -> Option<Self> {
                match id {
                    $kind_id => Some(Self::$kind),
                    $($($id => Some(Self::$v),)+)+
                    _ => None,
                }
            }

            #[allow(dead_code)]
            pub(crate) fn from_name(name: &str) -> Option<Self> {
                match name {
                    $kind_name => Some(Self::$kind),
                    $($($name => Some(Self::$v),)+)+
                    _ => None,
                }
            }
        }

        // Ids are dense from 0 and names distinct, so `from_id` covers
        // exactly the declared keys.
        const _: () = {
            let all = AttrKey::ALL;
            assert!(all.len() <= 256, "attribute key ids are u8");
            let mut seen = [false; AttrKey::ALL.len()];
            let mut i = 0;
            while i < all.len() {
                let id = all[i] as usize;
                assert!(id < all.len(), "attribute key ids must be dense from 0");
                assert!(!seen[id], "two attribute keys share an id");
                seen[id] = true;
                let mut j = i + 1;
                while j < all.len() {
                    assert!(
                        !crate::wire_format::const_str_eq(all[i].name(), all[j].name()),
                        "two attribute keys share a name"
                    );
                    j += 1;
                }
                i += 1;
            }
        };
    };
}

const fn name_before(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut index = 0;
    while index < a.len() && index < b.len() {
        if a[index] != b[index] {
            return a[index] < b[index];
        }
        index += 1;
    }
    a.len() < b.len()
}

attr_keys! {
    kind: Kind = 0, "kind";
    StrKey => Str {
        Name = 1, "name";
        NameEn = 2, "name_en";
        NameDe = 3, "name_de";
        Surface = 9, "surface";
        Tracktype = 10, "tracktype";
        Service = 11, "service";
        Bicycle = 14, "bicycle";
        Horse = 15, "horse";
        Ref = 16, "ref";
        Iata = 22, "iata";
        Housenumber = 23, "housenumber";
        Housename = 24, "housename";
        Amenity = 25, "amenity";
        Highway = 26, "highway";
        Office = 27, "office";
        Leisure = 28, "leisure";
        ManMade = 29, "man_made";
        Tourism = 30, "tourism";
        Cuisine = 31, "cuisine";
        Vending = 32, "vending";
        Religion = 33, "religion";
        Denomination = 34, "denomination";
        Sport = 35, "sport";
        TowerType = 36, "tower:type";
        Information = 37, "information";
        Shop = 43, "shop";
        Emergency = 44, "emergency";
        Historic = 45, "historic";
        Motorcar = 48, "motorcar";
        Foot = 49, "foot";
    }
    IntKey => Int {
        AdminLevel = 4, "admin_level";
        RefRows = 17, "ref_rows";
        RefCols = 18, "ref_cols";
        Population = 19, "population";
        Dummy = 47, "dummy";
    }
    BoolKey => Bool {
        Bridge = 5, "bridge";
        Tunnel = 6, "tunnel";
        Link = 7, "link";
        Rail = 8, "rail";
        Oneway = 12, "oneway";
        OnewayReverse = 13, "oneway_reverse";
        Maritime = 20, "maritime";
        Disputed = 21, "disputed";
        Atm = 38, "atm";
        RecyclingGlassBottles = 39, "recycling:glass_bottles";
        RecyclingPaper = 40, "recycling:paper";
        RecyclingClothes = 41, "recycling:clothes";
        RecyclingScrapMetal = 42, "recycling:scrap_metal";
    }
    FloatKey => Float {
        WayArea = 46, "way_area";
    }
}

/// Attribute value for a layer match. `Kind` carries the dictionary id of a
/// `wire_kinds!` value; it is a string to every consumer. `'a` is the tag
/// data the match was taken from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AttrValue<'a> {
    /// Borrowed from tag text: nodes and ways emit while their PBF block is
    /// alive. Relation matches outlive the block, so they are owned once
    /// through `Hits::into_owned` before they leave it.
    Str(Cow<'a, str>),
    Int(i64),
    Bool(bool),
    Float(f64),
    Kind(crate::wire_format::KindId),
}

impl AttrValue<'_> {
    /// The string a consumer sees, for `Str` and `Kind` values.
    #[cfg(test)]
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            Self::Kind(kind) => Some(kind.name()),
            Self::Int(_) | Self::Bool(_) | Self::Float(_) => None,
        }
    }
}

/// One attribute of a match. The typed constructors below ensure its value
/// has its key's declared type and `kind` comes from a `wire_kinds!` family.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Attr<'a> {
    pub(super) key: AttrKey,
    /// The first zoom the attribute is emitted at; 0 means always.
    pub(super) from_zoom: u8,
    pub(super) value: AttrValue<'a>,
}

impl<'a> Attr<'a> {
    /// Emit this attribute only from zoom `z` up.
    #[must_use]
    pub(crate) fn visible_from(mut self, z: u8) -> Self {
        self.from_zoom = z;
        self
    }

    pub(crate) fn key(&self) -> AttrKey {
        self.key
    }

    pub(crate) fn value(&self) -> &AttrValue<'a> {
        &self.value
    }

    /// The same attribute owning its string, free of the tag data.
    pub(crate) fn into_owned(self) -> Attr<'static> {
        let value = match self.value {
            AttrValue::Str(s) => AttrValue::Str(Cow::Owned(s.into_owned())),
            AttrValue::Int(v) => AttrValue::Int(v),
            AttrValue::Bool(v) => AttrValue::Bool(v),
            AttrValue::Float(v) => AttrValue::Float(v),
            AttrValue::Kind(v) => AttrValue::Kind(v),
        };
        Attr {
            key: self.key,
            from_zoom: self.from_zoom,
            value,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn min_zoom(&self) -> u8 {
        self.from_zoom
    }

    pub(crate) fn visible_at(&self, zoom: u8) -> bool {
        zoom >= self.from_zoom
    }

    /// A test attribute named by its key string, checked against the schema:
    /// an unknown key, a value of the wrong type or a kind missing from the
    /// dictionary panics. A `kind` string becomes the interned value.
    #[cfg(test)]
    pub(crate) fn for_test(name: &str, value: AttrValue<'a>, from_zoom: u8) -> Self {
        let key = AttrKey::from_name(name).unwrap_or_else(|| panic!("unknown key {name:?}"));
        let value = match (key, value) {
            (AttrKey::Kind, AttrValue::Str(s)) => {
                let id = crate::wire_format::KindId::for_test(&s)
                    .unwrap_or_else(|| panic!("kind {s:?} is not interned"));
                AttrValue::Kind(id)
            }
            (_, value) => value,
        };
        let declared = match &value {
            AttrValue::Str(_) | AttrValue::Kind(_) => ValueType::Str,
            AttrValue::Int(_) => ValueType::Int,
            AttrValue::Bool(_) => ValueType::Bool,
            AttrValue::Float(_) => ValueType::Float,
        };
        assert_eq!(declared, key.value_type(), "{name} value type");
        Self {
            key,
            from_zoom,
            value,
        }
    }
}

// The only constructors of `Attr`. Each takes the key enum of its value
// type. A `kind` comes from a `wire_kinds!` family directly or through
// its interned ID in the profile's tag rows.

fn attr(key: impl Into<AttrKey>, value: AttrValue<'_>) -> Attr<'_> {
    Attr {
        key: key.into(),
        from_zoom: 0,
        value,
    }
}

pub(crate) fn attr_kind(kind: impl WireKind) -> Attr<'static> {
    attr_kind_id(kind.kind_id())
}

pub(super) fn attr_kind_id(kind: crate::wire_format::KindId) -> Attr<'static> {
    attr(AttrKey::Kind, AttrValue::Kind(kind))
}

/// A string attribute borrowing tag text.
pub(crate) fn attr_dyn(key: StrKey, val: &str) -> Attr<'_> {
    attr(key, AttrValue::Str(Cow::Borrowed(val)))
}

/// A string attribute taking an already-owned transform of tag text.
pub(crate) fn attr_owned(key: StrKey, val: String) -> Attr<'static> {
    attr(key, AttrValue::Str(Cow::Owned(val)))
}

pub(crate) fn attr_int(key: IntKey, val: i64) -> Attr<'static> {
    attr(key, AttrValue::Int(val))
}

pub(crate) fn attr_bool(key: BoolKey, val: bool) -> Attr<'static> {
    attr(key, AttrValue::Bool(val))
}

pub(crate) fn attr_float(key: FloatKey, val: f64) -> Attr<'static> {
    attr(key, AttrValue::Float(val))
}

/// `name`, `name_en` and `name_de`, each from its own tag only. Shortbread
/// 1.0 lists the three independently. 1.1 replaces the fixed pair with
/// `name_<lang>` attributes that accompany a `name` ("wherever a feature has
/// a `name` attribute it also may have `name_xx`"), from an
/// implementation-defined language list; this profile's list is `en` and
/// `de`, so the declared fields are the same under both, and under 1.1 a
/// translation without a nonempty `name` is not emitted.
pub(crate) fn name_attrs<'a>(tags: &Tags<'a>, profile: super::Profile) -> SmallVec<[Attr<'a>; 8]> {
    let mut attrs = SmallVec::new();
    if let Some(v) = tags.get(k!("name"))
        && !v.is_empty()
    {
        attrs.push(attr_dyn(StrKey::Name, v));
    } else if profile.is_1_1() {
        return attrs;
    }
    if let Some(v) = tags.get(k!("name:en"))
        && !v.is_empty()
    {
        attrs.push(attr_dyn(StrKey::NameEn, v));
    }
    if let Some(v) = tags.get(k!("name:de"))
        && !v.is_empty()
    {
        attrs.push(attr_dyn(StrKey::NameDe, v));
    }
    attrs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_keep_schema_order_and_skip_empty_values() {
        let tags = Tags::new(&[("name:de", "Deutsch"), ("name:en", ""), ("name", "Local")]);
        let attrs = name_attrs(&tags, crate::shortbread::Profile::Shortbread1_0);
        let names: Vec<_> = attrs
            .iter()
            .map(|attr| (attr.key(), attr.value()))
            .collect();

        assert_eq!(
            names,
            [
                (
                    AttrKey::from(StrKey::Name),
                    &AttrValue::Str(Cow::Borrowed("Local"))
                ),
                (
                    AttrKey::from(StrKey::NameDe),
                    &AttrValue::Str(Cow::Borrowed("Deutsch"))
                ),
            ]
        );
    }

    /// Under 1.1 the translations accompany a `name`; under 1.0 each stands
    /// alone.
    #[test]
    fn translations_need_a_name_under_1_1() {
        use crate::shortbread::Profile;
        let translated = Tags::new(&[("name:en", "English"), ("name", "")]);
        assert_eq!(name_attrs(&translated, Profile::Shortbread1_0).len(), 1);
        assert!(name_attrs(&translated, Profile::Shortbread1_1).is_empty());
        let named = Tags::new(&[("name", "Local"), ("name:en", "English")]);
        assert_eq!(name_attrs(&named, Profile::Shortbread1_1).len(), 2);
    }
}
