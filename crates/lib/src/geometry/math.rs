//! Host-independent transcendentals.
//!
//! std's `f64::tan`, `tanh` and friends call the host C library, whose
//! results are not specified to the last bit and do change between glibc
//! releases: glibc 2.43 and 2.44 disagree on `tanh` and `sinh` for ordinary
//! inputs. Those bits reach the archive - `way_area` is a float attribute
//! hashed bit-exactly by the corpus, and boundary label zooms are area
//! thresholds - so a build that called the host libm reproduced only on a
//! host with the same C library. These wrappers route every transcendental
//! on an output path through the pure-Rust `libm` crate, built with
//! `force-soft-floats` so it takes no architecture-specific path, which makes
//! the results a function of the source alone.
//!
//! The std methods are banned in this crate by `disallowed-methods` in
//! `clippy.toml`; add a wrapper here rather than allowing one. The golden
//! tests below pin the bits, so a libm upgrade that moves them fails here
//! rather than surfacing as a corpus diff.

#[inline]
pub fn tan(x: f64) -> f64 {
    libm::tan(x)
}

#[inline]
pub fn cos(x: f64) -> f64 {
    libm::cos(x)
}

#[inline]
pub fn ln(x: f64) -> f64 {
    libm::log(x)
}

#[inline]
pub fn tanh(x: f64) -> f64 {
    libm::tanh(x)
}

#[inline]
pub fn atanh(x: f64) -> f64 {
    libm::atanh(x)
}

#[inline]
pub fn sinh(x: f64) -> f64 {
    libm::sinh(x)
}

#[inline]
pub fn atan(x: f64) -> f64 {
    libm::atan(x)
}

/// Bit-exact goldens. A failure means the math moved: a libm upgrade or a
/// formula change. Either way the archive's coordinates or `way_area` bits
/// move with it, so bump `CHECKPOINT_VERSION`, rotate the corpus, and only
/// then update the constants here.
#[cfg(test)]
mod tests {
    use super::super::polygon::area_sq_meters;
    use super::super::projection::{Point, init_lat_lut, merc_y_to_lat, project_e7};
    use xxhash_rust::xxh3::Xxh3;

    fn bits_digest(values: impl IntoIterator<Item = f64>) -> u64 {
        let mut h = Xxh3::new();
        for v in values {
            h.update(&v.to_bits().to_le_bytes());
        }
        h.digest()
    }

    #[test]
    fn latitude_lut_bits_are_pinned() {
        let lut = init_lat_lut();
        assert_eq!(lut.len(), 262_145);
        assert_eq!(
            bits_digest(lut.iter().copied()),
            6_019_226_701_654_724_187,
            "LUT digest"
        );
    }

    #[test]
    fn projection_and_inverse_bits_are_pinned() {
        let cases = [
            (0, 0),
            (556_761_000, 125_683_000),
            (-339_249_000, 184_241_000),
            (850_511_290, 1_799_999_999),
            (-850_511_290, -1_800_000_000),
            (601_234_567, 105_432_109),
        ];
        let mut values = Vec::new();
        for (lat, lon) in cases {
            let p = project_e7(lat, lon);
            values.push(p.x);
            values.push(p.y);
            values.push(merc_y_to_lat(p.y));
        }
        assert_eq!(
            bits_digest(values),
            2_504_751_128_909_502_711,
            "projection digest"
        );
    }

    #[test]
    fn ring_area_bits_are_pinned() {
        // A lake-sized quad with sloped edges (atanh path), a rectangle with
        // horizontal edges (tanh-only path), and a sloped triangle far north.
        let rings: [&[(f64, f64)]; 3] = [
            &[
                (0.5340, 0.3121),
                (0.5349, 0.3118),
                (0.5352, 0.3127),
                (0.5343, 0.3131),
            ],
            &[(0.53, 0.31), (0.54, 0.31), (0.54, 0.32), (0.53, 0.32)],
            &[(0.10, 0.05), (0.11, 0.052), (0.105, 0.061)],
        ];
        let areas = rings.map(|r| {
            let pts: Vec<Point> = r.iter().map(|&(x, y)| Point::new(x, y)).collect();
            area_sq_meters(&pts)
        });
        assert_eq!(
            bits_digest(areas),
            17_109_528_443_647_400_761,
            "area digest {areas:?}"
        );
    }
}
