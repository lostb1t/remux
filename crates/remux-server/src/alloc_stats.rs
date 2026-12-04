//! Heap statistics from the global allocator, so memory use can be
//! attributed without a profiler.

use serde::Serialize;

/// jemalloc's own accounting, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct AllocatorStats {
    /// Bytes handed out to the application (`stats.allocated`).
    pub allocated: u64,
    /// Bytes in physically resident pages mapped by the allocator
    /// (`stats.resident`).
    pub resident: u64,
    /// Bytes of virtual address space retained rather than returned to
    /// the OS (`stats.retained`).
    pub retained: u64,
}

/// Read the allocator statistics. Returns `None` when jemalloc is not
/// the active allocator (feature off, or the statistics are unavailable).
///
/// jemalloc caches its statistics until the epoch is advanced, so this
/// advances it once per call. Call it from a request handler, not from a
/// hot path.
#[cfg(feature = "jemalloc")]
pub fn allocator_stats() -> Option<AllocatorStats> {
    use tikv_jemalloc_ctl::{epoch, stats};

    epoch::advance().ok()?;
    let allocated = stats::allocated::read().ok()? as u64;
    // Nothing has been allocated through jemalloc: it is not the global
    // allocator in this process.
    if allocated == 0 {
        return None;
    }
    Some(AllocatorStats {
        allocated,
        resident: stats::resident::read().ok()? as u64,
        retained: stats::retained::read().ok()? as u64,
    })
}

#[cfg(not(feature = "jemalloc"))]
pub fn allocator_stats() -> Option<AllocatorStats> {
    None
}

// Tests run in the lib test binary, where `main.rs` is not linked, so
// install jemalloc as the allocator here.
#[cfg(all(test, feature = "jemalloc"))]
#[global_allocator]
static TEST_ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(all(test, feature = "jemalloc"))]
mod tests {
    use super::*;

    #[test]
    fn reports_heap_usage() {
        let ballast = vec![1u8; 4 * 1024 * 1024];
        let stats = allocator_stats().expect("jemalloc is the active allocator");
        assert!(stats.allocated >= ballast.len() as u64);
        assert!(stats.resident > 0);
        assert!(stats.retained > 0);
        drop(ballast);
    }
}
