//! Linear-time least rotation of an annotated cycle.

pub(crate) fn least_rotation_by(
    unique_len: usize,
    cmp: impl Fn(usize, usize) -> std::cmp::Ordering,
) -> usize {
    let (mut i, mut j, mut k) = (0usize, 1usize, 0usize);
    while i < unique_len && j < unique_len && k < unique_len {
        match cmp((i + k) % unique_len, (j + k) % unique_len) {
            std::cmp::Ordering::Equal => {
                k += 1;
                continue;
            }
            std::cmp::Ordering::Greater => i += k + 1,
            std::cmp::Ordering::Less => j += k + 1,
        }
        if i == j {
            j += 1;
        }
        k = 0;
    }
    i.min(j)
}
