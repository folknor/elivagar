//! Small local stand-ins for the brokkr internals the ported gate called.

use std::time::Duration;

/// Wall time in whole milliseconds, never rounding a nonzero span to 0.
pub(crate) fn duration_ms(duration: Duration) -> u64 {
    let ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    if ms == 0 && !duration.is_zero() {
        1
    } else {
        ms
    }
}

/// This process's peak resident set (`VmHWM`, kB). `None` when it cannot be
/// read or is not reported.
pub(crate) fn self_peak_rss_kb() -> Option<u64> {
    let contents = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb = contents.lines().find_map(|line| {
        let rest = line.strip_prefix("VmHWM:")?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })?;
    Some(kb).filter(|kb| *kb > 0)
}
