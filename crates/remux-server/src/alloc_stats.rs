//! Heap statistics from the global allocator, so memory use can be
//! attributed without a profiler. Exported as OTLP gauges when
//! `otlp_endpoint` is set.

/// jemalloc's own accounting, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
/// advances it once per call. Read it once per metrics export interval,
/// never from a request or hot path.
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

/// Register `remux.memory.jemalloc.{allocated,resident,retained}` as
/// observable gauges in bytes. The callbacks run only when the meter
/// provider collects, i.e. once per export interval.
#[cfg(feature = "jemalloc")]
pub fn register_gauges(meter: &opentelemetry::metrics::Meter) {
    let gauges: [(&'static str, &'static str, fn(&AllocatorStats) -> u64); 3] = [
        (
            "remux.memory.jemalloc.allocated",
            "Bytes allocated by the application",
            |s| s.allocated,
        ),
        (
            "remux.memory.jemalloc.resident",
            "Bytes in physically resident pages mapped by the allocator",
            |s| s.resident,
        ),
        (
            "remux.memory.jemalloc.retained",
            "Bytes of virtual memory retained by the allocator instead of returned to the OS",
            |s| s.retained,
        ),
    ];
    for (name, description, field) in gauges {
        meter
            .u64_observable_gauge(name)
            .with_description(description)
            .with_unit("By")
            .with_callback(move |observer| {
                if let Some(stats) = allocator_stats() {
                    observer.observe(field(&stats), &[]);
                }
            })
            .build();
    }
}

#[cfg(not(feature = "jemalloc"))]
pub fn register_gauges(_meter: &opentelemetry::metrics::Meter) {}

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

    #[test]
    fn meter_provider_exports_allocator_gauges() {
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let provider = crate::otel_meter_provider(exporter.clone());
        provider
            .force_flush()
            .unwrap();
        let exported: Vec<(String, String)> = exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(|rm| rm.scope_metrics())
            .flat_map(|sm| sm.metrics())
            .map(|m| {
                (
                    m.name()
                        .to_string(),
                    m.unit()
                        .to_string(),
                )
            })
            .collect();
        for name in [
            "remux.memory.jemalloc.allocated",
            "remux.memory.jemalloc.resident",
            "remux.memory.jemalloc.retained",
        ] {
            assert!(
                exported.contains(&(name.to_string(), "By".to_string())),
                "{name} missing from {exported:?}"
            );
        }
        provider
            .shutdown()
            .unwrap();
    }
}
