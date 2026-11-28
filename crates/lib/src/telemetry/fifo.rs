//! The sidecar FIFO writer, conforming to brokkr's marker and counter rules
//! (`brokkr man measure`, "Marker & counter rules").
//!
//! Clock: every stamp is microseconds on the boot clock (`CLOCK_BOOTTIME`,
//! which counts through suspend) since this process started. The origin is
//! the process start time from `/proc/self/stat` (field 22, boot-clock
//! ticks), read once and cached, so neither opening a FIFO nor a later run in
//! the same process moves it. procfs floors the start to a clock tick, so a
//! stamp overstates process age by under one tick (10 ms at `CLK_TCK=100`),
//! never understates it. Limitation: on a kernel that exports host ticks in
//! procfs while the process sits in a time namespace with a boot-time offset
//! (upstream 5.10; from 5.11 procfs applies the reader's offset and the two
//! readings cancel), the subtraction is wrong. brokkr spawns its children in
//! the root time namespace.
//!
//! Delivery: each line, newline included, goes out in one `write` of at most
//! [`MAX_LINE_BYTES`] on a non-blocking descriptor that must be a FIFO, so a
//! line arrives whole or not at all. Every line that is not delivered while
//! `BROKKR_MARKER_FIFO` is set - open failure, not a FIFO, unreadable clock,
//! oversize, full pipe, gone reader, short write - counts into a drop total
//! that [`emit_fifo_drops`] reports as `sidecar_fifo_dropped_lines`. That
//! counter rides the same lossy channel, so it is a best-effort producer-side
//! snapshot: it cannot prove the capture complete, and its absence (an error
//! exit, a `--stop`) means unknown.
//!
//! Host precondition: a write to a FIFO whose reader is gone raises SIGPIPE.
//! Rust binaries start with SIGPIPE ignored, so the `elivagar` binary sees
//! `EPIPE`; a foreign host embedding the library must ignore SIGPIPE too. The
//! library does not touch process-wide signal dispositions.
//!
//! Resolution: `BROKKR_MARKER_FIFO` is read on every emission and the
//! descriptor is cached by path, so sequential library runs in one process
//! can use different FIFOs. [`reset_fifo`] (run entry) drops the cached
//! descriptor so a FIFO recreated at the same path is reopened; any failed or
//! short write also evicts it.

use std::sync::atomic::{AtomicU64, Ordering};

/// brokkr's single-write bound per line, newline included.
const MAX_LINE_BYTES: usize = 512;

/// Lines not delivered since the last [`reset_fifo`].
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// The four tile generation phases with sidecar markers.
#[derive(Clone, Copy)]
#[allow(
    clippy::enum_variant_names,
    reason = "Phase12 is the pipeline phase name"
)]
pub(crate) enum Phase {
    Phase12,
    Ocean,
    Sort,
    Assemble,
}

impl Phase {
    /// Emit the phase's start marker if the sidecar is active.
    pub(crate) fn start(self) {
        write_line(|us| marker_line(us, self.marker_names().0));
    }

    /// Emit the phase's end marker if the sidecar is active.
    pub(crate) fn end(self) {
        write_line(|us| marker_line(us, self.marker_names().1));
    }

    fn marker_names(self) -> (&'static str, &'static str) {
        match self {
            Self::Phase12 => ("PHASE12_START", "PHASE12_END"),
            Self::Ocean => ("OCEAN_START", "OCEAN_END"),
            Self::Sort => ("SORT_START", "SORT_END"),
            Self::Assemble => ("ASSEMBLE_START", "ASSEMBLE_END"),
        }
    }
}

fn marker_line(us: u64, name: &str) -> String {
    format!("{us} {name}\n")
}

fn counter_line(us: u64, name: &str, value: i64) -> String {
    format!("{us} @{name}={value}\n")
}

/// Emit a named counter value to the sidecar profiler, if active.
///
/// Counters carry application-level data through the same FIFO as phase
/// markers. The `@` prefix distinguishes counters from markers in the protocol.
///
/// Format: `<timestamp_us> @<name>=<value>\n`
pub(crate) fn emit_counter(name: &str, value: i64) {
    write_line(|us| counter_line(us, name, value));
}

pub(crate) fn emit_counter_u64(name: &str, value: u64) {
    emit_counter(name, i64::try_from(value).unwrap_or(i64::MAX));
}

pub(crate) fn emit_counter_usize(name: &str, value: usize) {
    emit_counter(name, i64::try_from(value).unwrap_or(i64::MAX));
}

/// Report the drop total as `sidecar_fifo_dropped_lines`. Call after the last
/// other emission of a successful run.
pub(crate) fn emit_fifo_drops() {
    emit_counter_u64(
        "sidecar_fifo_dropped_lines",
        DROPPED.load(Ordering::Relaxed),
    );
}

/// Zero the drop total and drop the cached descriptor. Called at run entry.
pub(crate) fn reset_fifo() {
    DROPPED.store(0, Ordering::Relaxed);
    #[cfg(target_os = "linux")]
    {
        *linux::lock() = None;
    }
}

fn count_drop() {
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
fn write_line(encode: impl FnOnce(u64) -> String) {
    linux::write_line(encode);
}

/// brokkr's sidecar is Linux-only (boot clock, procfs sampling), so elsewhere
/// the channel does not exist.
#[cfg(not(target_os = "linux"))]
fn write_line(encode: impl FnOnce(u64) -> String) {
    let _ = encode;
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{MAX_LINE_BYTES, count_drop};
    use std::io::Write;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    pub(super) struct FifoState {
        path: PathBuf,
        file: std::fs::File,
    }

    static STATE: Mutex<Option<FifoState>> = Mutex::new(None);
    static ORIGIN_NS: OnceLock<u64> = OnceLock::new();

    pub(super) fn lock() -> MutexGuard<'static, Option<FifoState>> {
        STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn write_line(encode: impl FnOnce(u64) -> String) {
        let mut state = lock();
        let Some(path) = std::env::var_os("BROKKR_MARKER_FIFO") else {
            *state = None;
            return;
        };
        let path = PathBuf::from(path);
        if state.as_ref().is_none_or(|cached| cached.path != path) {
            *state = None;
            match open_fifo(&path) {
                Some(file) => *state = Some(FifoState { path, file }),
                None => {
                    count_drop();
                    return;
                }
            }
        }
        let Some(us) = stamp_us() else {
            count_drop();
            return;
        };
        let line = encode(us);
        if line.len() > MAX_LINE_BYTES {
            count_drop();
            return;
        }
        let Some(cached) = state.as_ref() else {
            return;
        };
        match (&cached.file).write(line.as_bytes()) {
            Ok(n) if n == line.len() => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => count_drop(),
            // A gone reader, a short write or any other failure: abandon the
            // descriptor so the next emission reopens the path.
            _ => {
                count_drop();
                *state = None;
            }
        }
    }

    /// Open the path non-blocking for writing, refusing anything but a FIFO:
    /// on a regular file the all-or-nothing line guarantee does not hold.
    fn open_fifo(path: &std::path::Path) -> Option<std::fs::File> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        file.metadata().ok()?.file_type().is_fifo().then_some(file)
    }

    /// Microseconds on the boot clock since process start, or `None` when a
    /// clock cannot be read or the difference is negative.
    fn stamp_us() -> Option<u64> {
        let origin = match ORIGIN_NS.get() {
            Some(ns) => *ns,
            None => {
                let ns = process_start_ns()?;
                *ORIGIN_NS.get_or_init(|| ns)
            }
        };
        boot_now_ns()?.checked_sub(origin).map(|ns| ns / 1_000)
    }

    fn boot_now_ns() -> Option<u64> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime writes one timespec through a valid pointer.
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut ts) } != 0 {
            return None;
        }
        let secs = u64::try_from(ts.tv_sec).ok()?;
        let nanos = u64::try_from(ts.tv_nsec).ok()?;
        secs.checked_mul(1_000_000_000)?.checked_add(nanos)
    }

    fn process_start_ns() -> Option<u64> {
        // SAFETY: sysconf takes an integer name and reads no memory.
        let ticks_per_sec = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        let stat = std::fs::read("/proc/self/stat").ok()?;
        let ticks = start_ticks(&stat)?;
        ticks
            .checked_mul(1_000_000_000)
            .map(|n| n / ticks_per_sec.max(1))
    }

    /// Field 22 (`starttime`) of a `/proc/<pid>/stat` line. The command name
    /// (field 2) may hold spaces, `)` or non-UTF-8 bytes, so fields are
    /// counted from after its last `)`, where field 3 starts.
    pub(super) fn start_ticks(stat: &[u8]) -> Option<u64> {
        let close = stat.iter().rposition(|&b| b == b')')?;
        let field = stat[close + 1..]
            .split(|&b| b == b' ')
            .filter(|f| !f.is_empty())
            .nth(22 - 3)?;
        std::str::from_utf8(field).ok()?.trim().parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_LINE_BYTES, Phase, counter_line, marker_line};

    #[test]
    fn phase_marker_names_match_the_sidecar_protocol() {
        assert_eq!(
            Phase::Phase12.marker_names(),
            ("PHASE12_START", "PHASE12_END")
        );
        assert_eq!(Phase::Ocean.marker_names(), ("OCEAN_START", "OCEAN_END"));
        assert_eq!(Phase::Sort.marker_names(), ("SORT_START", "SORT_END"));
        assert_eq!(
            Phase::Assemble.marker_names(),
            ("ASSEMBLE_START", "ASSEMBLE_END")
        );
    }

    #[test]
    fn lines_encode_byte_exact() {
        assert_eq!(marker_line(42, "PASS1_END").as_bytes(), b"42 PASS1_END\n");
        assert_eq!(counter_line(42, "nodes", -7).as_bytes(), b"42 @nodes=-7\n");
        assert_eq!(
            counter_line(0, "x", i64::MIN).as_bytes(),
            b"0 @x=-9223372036854775808\n"
        );
    }

    #[test]
    fn the_line_bound_counts_the_newline() {
        let name = "a".repeat(MAX_LINE_BYTES - "1 \n".len());
        assert_eq!(marker_line(1, &name).len(), MAX_LINE_BYTES);
        assert_eq!(marker_line(10, &name).len(), MAX_LINE_BYTES + 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn start_ticks_skips_a_hostile_command_name() {
        let tail = (3..=21)
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let mut stat = b"123 (a) b\xff )c) ".to_vec();
        stat.extend_from_slice(tail.as_bytes());
        stat.extend_from_slice(b" 98765 23 24\n");
        assert_eq!(super::linux::start_ticks(&stat), Some(98765));
        assert_eq!(super::linux::start_ticks(b"no paren"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_reads_its_own_start() {
        let stat = std::fs::read("/proc/self/stat").expect("procfs");
        assert!(super::linux::start_ticks(&stat).is_some());
    }
}
