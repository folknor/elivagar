//! An element's tags, indexed once for the profile's matchers.
//!
//! Every OSM key the Shortbread profile reads is a [`Key`]: the vocabulary is
//! closed, so a lookup names its key at compile time (`k!("highway")`, which
//! fails the build for a key outside the vocabulary) and never compares key
//! strings at match time. [`Tags::new`] walks the element's pairs once,
//! classifying each key through a compile-time perfect hash and recording
//! where each known key first occurs and whether it occurs again. Lookups are
//! then a table read instead of a scan of the pairs; the profile issues
//! dozens of them per element (each row table probes its keys, and every
//! layer of the geometry's layer set runs), almost all for keys the element
//! does not carry.
//!
//! The semantics are the linear scan's, exactly. `get` and `has` read a key's
//! first occurrence. `has_value` and `has_any` look at every occurrence: with
//! the key's duplicate bit clear the first occurrence is the only one, and
//! with it set they fall back to scanning the pairs. An element with more
//! pairs than the u8 positions can address is not indexed and scans for
//! every lookup.
//!
//! A sort plus binary search was tried once and lost (+55% on the Denmark PBF
//! phase): it paid an `O(n log n)` setup per element and still compared
//! strings per lookup. This index costs one hash per tag and makes each
//! lookup constant time.
//!
//! A per-PBF-block dictionary over string-table ids, classifying each key id
//! once per block, was refused on arithmetic. The hash it would replace is
//! a short FNV-1a, one table read and one compare: on the order of a
//! billion tagged planet elements at about three tags and ten nanoseconds
//! each, some 30 core-seconds, about 0.35% of the planet read's CPU. The
//! dictionary would trade that for an id-indexed load plus a per-block
//! build, and still has to resolve value strings, walk the indices checked
//! (an invalid value id on an irrelevant key must still fail the element),
//! and give equal key text at two ids one classification and the duplicate
//! bit. Reopen only on a profile pricing key classification and key-string
//! lookup at a material share of way-worker CPU, with enough repeated key
//! ids per block to amortize the build.

macro_rules! keys {
    ($($variant:ident = $name:literal),+ $(,)?) => {
        /// An OSM key the profile reads.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u8)]
        pub(crate) enum Key {
            $($variant,)+
        }

        const KEY_NAMES: &[&str] = &[$($name),+];
        /// Every key, by discriminant.
        const KEY_ALL: &[Key] = &[$(Key::$variant),+];
    };
}

keys! {
    AddrHousename = "addr:housename",
    AddrHousenumber = "addr:housenumber",
    AdminLevel = "admin_level",
    Aerialway = "aerialway",
    Aeroway = "aeroway",
    Amenity = "amenity",
    Area = "area",
    AreaAeroway = "area:aeroway",
    Atm = "atm",
    Bicycle = "bicycle",
    Boundary = "boundary",
    Bridge = "bridge",
    Building = "building",
    BuildingLevels = "building:levels",
    Capital = "capital",
    Covered = "covered",
    Cuisine = "cuisine",
    Denomination = "denomination",
    Disputed = "disputed",
    Ele = "ele",
    Emergency = "emergency",
    Height = "height",
    Highway = "highway",
    Historic = "historic",
    Horse = "horse",
    Iata = "iata",
    Information = "information",
    Landuse = "landuse",
    Layer = "layer",
    Leisure = "leisure",
    ManMade = "man_made",
    Maritime = "maritime",
    Military = "military",
    MinHeight = "min_height",
    MotorVehicle = "motor_vehicle",
    MountainPass = "mountain_pass",
    Name = "name",
    NameDe = "name:de",
    NameEn = "name:en",
    Natural = "natural",
    Office = "office",
    Oneway = "oneway",
    Place = "place",
    Population = "population",
    Railway = "railway",
    RecyclingClothes = "recycling:clothes",
    RecyclingGlassBottles = "recycling:glass_bottles",
    RecyclingPaper = "recycling:paper",
    RecyclingScrapMetal = "recycling:scrap_metal",
    Ref = "ref",
    Religion = "religion",
    Route = "route",
    Service = "service",
    Shop = "shop",
    Sport = "sport",
    Surface = "surface",
    Tourism = "tourism",
    TowerType = "tower:type",
    Tracktype = "tracktype",
    Tunnel = "tunnel",
    Type = "type",
    Vending = "vending",
    Waterway = "waterway",
    Wetland = "wetland",
}

const KEY_COUNT: usize = KEY_NAMES.len();
const _: () = assert!(KEY_COUNT <= 128, "the duplicate bits are one u128");

impl Key {
    /// The key named `name`. Evaluated in a constant (see `k!`), an unknown
    /// name fails the build.
    pub(crate) const fn of(name: &str) -> Key {
        let mut i = 0;
        while i < KEY_COUNT {
            if const_str_eq(KEY_NAMES[i], name) {
                return KEY_ALL[i];
            }
            i += 1;
        }
        panic!("not a key the Shortbread profile reads")
    }

    pub(crate) const fn name(self) -> &'static str {
        KEY_NAMES[self as usize]
    }
}

const _: () = {
    let mut i = 0;
    while i < KEY_COUNT {
        assert!(KEY_ALL[i] as usize == i);
        let mut j = i + 1;
        while j < KEY_COUNT {
            assert!(
                !const_str_eq(KEY_NAMES[i], KEY_NAMES[j]),
                "duplicate key name"
            );
            j += 1;
        }
        i += 1;
    }
};

/// A compile-time [`Key`]: `k!("highway")`. An unknown key fails the build.
macro_rules! k {
    ($name:literal) => {{
        const KEY: $crate::shortbread::tags::Key = $crate::shortbread::tags::Key::of($name);
        KEY
    }};
}
pub(crate) use k;

const fn const_str_eq(a: &str, b: &str) -> bool {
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

// ---------------------------------------------------------------------------
// Perfect hash over the vocabulary
// ---------------------------------------------------------------------------

const SLOT_BITS: u32 = 10;
const SLOTS: usize = 1 << SLOT_BITS;
const NO_KEY: u8 = u8::MAX;

const MAX_KEY_LEN: usize = {
    let mut max = 0;
    let mut i = 0;
    while i < KEY_COUNT {
        if KEY_NAMES[i].len() > max {
            max = KEY_NAMES[i].len();
        }
        i += 1;
    }
    max
};

#[inline]
const fn slot(bytes: &[u8], seed: u32) -> usize {
    let mut h = seed;
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u32;
        h = h.wrapping_mul(0x0100_0193);
        i += 1;
    }
    (h >> (32 - SLOT_BITS)) as usize
}

const fn try_table(seed: u32) -> Option<[u8; SLOTS]> {
    let mut table = [NO_KEY; SLOTS];
    let mut i = 0;
    while i < KEY_COUNT {
        let s = slot(KEY_NAMES[i].as_bytes(), seed);
        if table[s] != NO_KEY {
            return None;
        }
        // KEY_COUNT <= 128, so the index fits.
        #[allow(clippy::cast_possible_truncation)]
        {
            table[s] = i as u8;
        }
        i += 1;
    }
    Some(table)
}

/// The first FNV-1a offset basis, counting up from the standard one, under
/// which every vocabulary key has its own slot. A vocabulary change re-runs
/// the search at compile time.
const HASH: (u32, [u8; SLOTS]) = {
    let mut seed: u32 = 0x811c_9dc5;
    let mut tries = 0;
    loop {
        if let Some(table) = try_table(seed) {
            break (seed, table);
        }
        seed = seed.wrapping_add(1);
        tries += 1;
        assert!(
            tries < 100_000,
            "no collision-free seed for the key vocabulary"
        );
    }
};

#[inline]
fn classify(key: &str) -> Option<Key> {
    if key.len() > MAX_KEY_LEN {
        return None;
    }
    let index = HASH.1[slot(key.as_bytes(), HASH.0)];
    if index == NO_KEY {
        return None;
    }
    let candidate = KEY_ALL[usize::from(index)];
    (candidate.name() == key).then_some(candidate)
}

// ---------------------------------------------------------------------------
// The indexed element
// ---------------------------------------------------------------------------

const ABSENT: u8 = u8::MAX;

pub(crate) struct Tags<'a> {
    pairs: &'a [(&'a str, &'a str)],
    /// Position of each key's first occurrence, `ABSENT` if it has none.
    /// Unused when `indexed` is false.
    first: [u8; KEY_COUNT],
    /// Keys occurring more than once.
    dup: u128,
    /// Whether every position fits below `ABSENT`.
    indexed: bool,
}

impl<'a> Tags<'a> {
    pub(crate) fn new(pairs: &'a [(&'a str, &'a str)]) -> Self {
        let mut tags = Tags {
            pairs,
            first: [ABSENT; KEY_COUNT],
            dup: 0,
            indexed: pairs.len() < usize::from(ABSENT),
        };
        if tags.indexed {
            for (position, (key, _)) in pairs.iter().enumerate() {
                if let Some(key) = classify(key) {
                    let slot = &mut tags.first[key as usize];
                    if *slot == ABSENT {
                        // `indexed` bounds the position below ABSENT.
                        #[allow(clippy::cast_possible_truncation)]
                        {
                            *slot = position as u8;
                        }
                    } else {
                        tags.dup |= 1 << (key as u32);
                    }
                }
            }
        }
        tags
    }

    /// The value of the key's first occurrence.
    #[inline]
    pub(crate) fn get(&self, key: Key) -> Option<&'a str> {
        if !self.indexed {
            let name = key.name();
            return self.pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
        }
        let position = self.first[key as usize];
        (position != ABSENT).then(|| self.pairs[usize::from(position)].1)
    }

    #[inline]
    pub(crate) fn has(&self, key: Key) -> bool {
        self.get(key).is_some()
    }

    /// Whether any occurrence of the key has the value.
    #[inline]
    pub(crate) fn has_value(&self, key: Key, val: &str) -> bool {
        self.any(key, |v| v == val)
    }

    /// Whether any occurrence of the key has one of the values.
    #[inline]
    pub(crate) fn has_any(&self, key: Key, vals: &[&str]) -> bool {
        self.any(key, |v| vals.contains(&v))
    }

    #[inline]
    fn any(&self, key: Key, pred: impl Fn(&str) -> bool) -> bool {
        if !self.indexed || self.dup & (1 << (key as u32)) != 0 {
            let name = key.name();
            return self.pairs.iter().any(|(k, v)| *k == name && pred(v));
        }
        self.get(key).is_some_and(pred)
    }
}
