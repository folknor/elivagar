use std::io::Write;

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
        write_marker(self.marker_names().0);
    }

    /// Emit the phase's end marker if the sidecar is active.
    pub(crate) fn end(self) {
        write_marker(self.marker_names().1);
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

/// Emit a named phase marker to the sidecar profiler, if active.
///
/// The timestamp is monotonic microseconds from the first successful open of
/// the current `BROKKR_MARKER_FIFO` path in this process. Changing the path
/// opens a new FIFO and starts a new timestamp origin. If no sidecar is
/// running, this is a no-op. If the FIFO buffer is full, the marker is
/// silently dropped.
fn write_marker(name: &str) {
    write_fifo(|f, us| {
        drop((&*f).write_all(format!("{us} {name}\n").as_bytes()));
    });
}

/// Emit a named counter value to the sidecar profiler, if active.
///
/// Counters carry application-level data through the same FIFO as phase
/// markers. The `@` prefix distinguishes counters from markers in the protocol.
///
/// Format: `<timestamp_us> @<name>=<value>\n`
pub(crate) fn emit_counter(name: &str, value: i64) {
    write_fifo(|f, us| {
        drop((&*f).write_all(format!("{us} @{name}={value}\n").as_bytes()));
    });
}

pub(crate) fn emit_counter_u64(name: &str, value: u64) {
    emit_counter(name, i64::try_from(value).unwrap_or(i64::MAX));
}

pub(crate) fn emit_counter_usize(name: &str, value: usize) {
    emit_counter(name, i64::try_from(value).unwrap_or(i64::MAX));
}

/// Shared FIFO write logic for markers and counters.
fn write_fifo(f: impl FnOnce(&std::fs::File, u128)) {
    #[cfg(unix)]
    use std::sync::{Mutex, OnceLock};

    // Keep the path with the descriptor so sequential library runs can use
    // different sidecar FIFOs in one process.
    #[cfg(unix)]
    struct FifoState {
        path: std::path::PathBuf,
        file: std::fs::File,
        start: std::time::Instant,
    }

    #[cfg(unix)]
    static STATE: OnceLock<Mutex<Option<FifoState>>> = OnceLock::new();

    #[cfg(unix)]
    {
        let state = STATE.get_or_init(|| Mutex::new(None));
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(path) = std::env::var_os("BROKKR_MARKER_FIFO") else {
            *state = None;
            return;
        };
        let path = std::path::PathBuf::from(path);

        if state.as_ref().is_none_or(|cached| cached.path != path) {
            use std::os::unix::fs::OpenOptionsExt;
            #[cfg(target_os = "linux")]
            const O_NONBLOCK: i32 = 0x800;
            #[cfg(target_os = "macos")]
            const O_NONBLOCK: i32 = 0x0004;
            let Ok(file) = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(O_NONBLOCK)
                .open(&path)
            else {
                *state = None;
                return;
            };
            *state = Some(FifoState {
                path,
                file,
                start: std::time::Instant::now(),
            });
        }

        if let Some(cached) = state.as_ref() {
            let us = cached.start.elapsed().as_micros();
            f(&cached.file, us);
        }
    }

    #[cfg(not(unix))]
    {
        let _ = f;
    }
}

#[cfg(test)]
mod tests {
    use super::Phase;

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
}
