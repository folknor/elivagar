/// Tag lookup helper. Uses linear scan - with 3-15 tags per OSM element,
/// this is faster than sorting + binary search. Binary search was tried
/// (ca6f17e) and reverted: sort_unstable_by_key on every element plus
/// binary_search_by_key on every lookup added +55% to the PBF phase on
/// Denmark (20s to 31s). Linear scan wins at this size because the slice
/// fits in a cache line, key comparisons short-circuit on first byte
/// mismatch, and there's zero per-element setup cost.
pub(crate) struct Tags<'a>(pub(crate) &'a [(&'a str, &'a str)]);

impl<'a> Tags<'a> {
    pub(crate) fn get(&self, key: &str) -> Option<&'a str> {
        self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    pub(crate) fn has(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| *k == key)
    }

    pub(crate) fn has_value(&self, key: &str, val: &str) -> bool {
        self.0.iter().any(|(k, v)| *k == key && *v == val)
    }

    pub(crate) fn has_any(&self, key: &str, vals: &[&str]) -> bool {
        self.0.iter().any(|(k, v)| *k == key && vals.contains(v))
    }
}
