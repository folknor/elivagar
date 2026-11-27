#[cfg(all(target_os = "linux", target_env = "gnu"))]
use super::fifo::emit_counter_usize;

/// Snapshot glibc's heap accounting at a phase boundary and emit it as
/// `malloc_held_<boundary>` / `malloc_live_<boundary>` counters (bytes).
///
/// `held` is arena + hblkhd: everything glibc has taken from the OS for the
/// heap, whether or not it is in use. `live` is uordblks + hblkhd: what the
/// program actually holds allocated. `held - live` is allocator retention -
/// the free-list and arena memory glibc keeps rather than returning, the
/// glibc analogue of the `mi_commit`-vs-RSS gap that flagged the 2026-07-14
/// regression under mimalloc. RSS, peak RSS, and page faults are already
/// covered per phase by the sidecar's /proc sampler.
///
/// mallinfo2 became a live signal again when mimalloc was removed
/// (2026-07-15): under a non-glibc global allocator it only saw
/// glibc-direct allocations - a few MB against a multi-GB RSS - which is
/// why the mimalloc-era binary read `mi_process_info` here instead.
/// Old sidecar rows therefore carry `mi_commit_<boundary>` counters, not
/// these. hotpath-alloc's CountingAllocator wraps the system allocator, so
/// the reading stays meaningful in every build.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn emit_alloc_boundary(boundary: &str) {
    // SAFETY: mallinfo2 fills and returns a struct by value; it reads no
    // input and is safe to call from any thread.
    let info = unsafe { libc::mallinfo2() };
    emit_counter_usize(&format!("malloc_held_{boundary}"), info.arena + info.hblkhd);
    emit_counter_usize(
        &format!("malloc_live_{boundary}"),
        info.uordblks + info.hblkhd,
    );
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn emit_alloc_boundary(_boundary: &str) {}
