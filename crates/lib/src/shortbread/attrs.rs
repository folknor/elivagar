use super::{Attr, AttrKey, AttrValue, BoolKey, FloatKey, IntKey, StrKey, Tags, WireKind};
use smallvec::SmallVec;
use std::borrow::Cow;

// The only constructors of `Attr`. Each takes the key enum of its value
// type. A `kind` comes from a `wire_kinds!` family directly or through
// its interned ID in the profile's tag rows.

fn attr(key: impl Into<AttrKey>, value: AttrValue) -> Attr {
    Attr {
        key: key.into(),
        from_zoom: 0,
        value,
    }
}

pub(crate) fn attr_kind(kind: impl WireKind) -> Attr {
    attr_kind_id(kind.kind_id())
}

pub(super) fn attr_kind_id(kind: crate::wire_format::KindId) -> Attr {
    attr(AttrKey::Kind, AttrValue::Kind(kind))
}

pub(crate) fn attr_str(key: StrKey, val: &'static str) -> Attr {
    attr(key, AttrValue::Str(Cow::Borrowed(val)))
}

/// A string attribute copied from tag text.
pub(crate) fn attr_dyn(key: StrKey, val: &str) -> Attr {
    attr(key, AttrValue::Str(Cow::Owned(val.to_string())))
}

pub(crate) fn attr_int(key: IntKey, val: i64) -> Attr {
    attr(key, AttrValue::Int(val))
}

pub(crate) fn attr_bool(key: BoolKey, val: bool) -> Attr {
    attr(key, AttrValue::Bool(val))
}

pub(crate) fn attr_float(key: FloatKey, val: f64) -> Attr {
    attr(key, AttrValue::Float(val))
}

pub(crate) fn name_attrs(tags: &Tags<'_>) -> SmallVec<[Attr; 8]> {
    let mut attrs = SmallVec::new();
    if let Some(v) = tags.get("name")
        && !v.is_empty()
    {
        attrs.push(attr_dyn(StrKey::Name, v));
    }
    if let Some(v) = tags.get("name:en")
        && !v.is_empty()
    {
        attrs.push(attr_dyn(StrKey::NameEn, v));
    }
    if let Some(v) = tags.get("name:de")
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
        let tags = Tags(&[("name:de", "Deutsch"), ("name:en", ""), ("name", "Local")]);
        let attrs = name_attrs(&tags);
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
}
