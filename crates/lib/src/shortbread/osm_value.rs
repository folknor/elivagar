//! Parsing policies for numeric OpenStreetMap tag values.
//!
//! Only integers are read today (place population). The length and count
//! parsers that served building heights and peak elevations went with those
//! attributes, which Shortbread 1.0 does not define.

/// Parse an integer using the legacy integer-tag locale policy: commas are
/// always removed as grouping separators, so `"1,5"` means 15. Decimal
/// separators are not accepted. Whitespace is not stripped here.
pub(crate) fn parse_int(raw: &str) -> Option<i64> {
    raw.parse::<i64>()
        .ok()
        .or_else(|| raw.replace(',', "").parse::<i64>().ok())
}
