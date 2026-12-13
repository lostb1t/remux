use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use dashmap::DashMap;

use crate::db;

/// Sliding window for counting consecutive transport/outage failures.
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// Consecutive service-level failures needed to trip the cooldown breaker.
const FAILURE_THRESHOLD: u32 = 2;
/// How long an unhealthy service is demoted before allowing a half-open retry.
const COOLDOWN_TTL: Duration = Duration::from_secs(180);

#[derive(Debug, Clone)]
struct ServiceHealthEntry {
    failures: u32,
    first_failure_at: Instant,
    unhealthy_until: Option<Instant>,
}

/// Lightweight in-memory circuit breaker tracking transient outages per
/// upstream debrid service, addon, or host.
#[derive(Clone, Default)]
pub struct ServiceHealthTracker {
    entries: Arc<DashMap<String, ServiceHealthEntry>>,
}

impl ServiceHealthTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a transport/outage failure for `key`. Trips cooldown once
    /// `FAILURE_THRESHOLD` failures occur within `FAILURE_WINDOW`.
    pub fn record_failure(&self, key: &str) {
        self.record_failure_at(key, Instant::now());
    }

    pub(crate) fn record_failure_at(&self, key: &str, now: Instant) {
        self.entries
            .entry(key.to_string())
            .and_modify(|entry| {
                if now.duration_since(entry.first_failure_at) > FAILURE_WINDOW {
                    entry.failures = 1;
                    entry.first_failure_at = now;
                    entry.unhealthy_until = None;
                } else {
                    entry.failures = entry
                        .failures
                        .saturating_add(1);
                    if entry.failures >= FAILURE_THRESHOLD {
                        entry.unhealthy_until = Some(now + COOLDOWN_TTL);
                    }
                }
            })
            .or_insert_with(|| ServiceHealthEntry {
                failures: 1,
                first_failure_at: now,
                unhealthy_until: None,
            });
    }

    /// Clear any recorded failures or active cooldown for `key`.
    pub fn record_success(&self, key: &str) {
        self.entries
            .remove(key);
    }

    /// Whether `key` is currently in cooldown. Expired entries allow a
    /// half-open retry naturally.
    pub fn is_unhealthy(&self, key: &str) -> bool {
        self.is_unhealthy_at(key, Instant::now())
    }

    pub(crate) fn is_unhealthy_at(&self, key: &str, now: Instant) -> bool {
        let Some(entry) = self
            .entries
            .get(key)
        else {
            return false;
        };
        entry
            .unhealthy_until
            .is_some_and(|until| now < until)
    }
}

/// Canonical service identity key for failover and circuit-breaking:
/// prefers `service_id` (e.g. `"realdebrid"`, `"torbox"`), falling back to
/// `addon_id`, then upstream HTTP host. Returns `None` for local/P2P sources.
pub(crate) fn stream_service_key(media: &db::Media) -> Option<String> {
    let si = media
        .stream_info
        .as_ref()?;
    if let Some(sid) = si
        .service_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("service:{}", sid.to_ascii_lowercase()));
    }
    if let Some(addon_id) = si.addon_id {
        return Some(format!("addon:{addon_id}"));
    }
    if let Some(host) = si
        .descriptor
        .as_http_url()
        .and_then(|u| reqwest::Url::parse(u).ok())
        .and_then(|u| {
            u.host_str()
                .map(|h| h.to_ascii_lowercase())
        })
    {
        return Some(format!("host:{host}"));
    }
    None
}

/// Stably moves streams from unhealthy services behind streams from healthy
/// services. No-op if all streams are unhealthy or none are.
pub(crate) fn demote_unhealthy_streams(
    streams: &mut [db::Media],
    tracker: &ServiceHealthTracker,
) {
    demote_unhealthy_streams_at(streams, tracker, Instant::now());
}

pub(crate) fn demote_unhealthy_streams_at(
    streams: &mut [db::Media],
    tracker: &ServiceHealthTracker,
    now: Instant,
) {
    if streams.len() < 2 {
        return;
    }
    let has_healthy = streams
        .iter()
        .any(|s| {
            stream_service_key(s).is_none_or(|key| !tracker.is_unhealthy_at(&key, now))
        });
    if !has_healthy {
        return;
    }
    streams.sort_by_key(|s| {
        stream_service_key(s).is_some_and(|key| tracker.is_unhealthy_at(&key, now))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_trips_after_threshold_and_recovers_on_success_or_ttl() {
        let tracker = ServiceHealthTracker::new();
        let t0 = Instant::now();

        assert!(!tracker.is_unhealthy_at("service:realdebrid", t0));
        tracker.record_failure_at("service:realdebrid", t0);
        assert!(
            !tracker.is_unhealthy_at("service:realdebrid", t0 + Duration::from_secs(1)),
            "single failure must not trip breaker"
        );

        tracker.record_failure_at("service:realdebrid", t0 + Duration::from_secs(5));
        assert!(
            tracker.is_unhealthy_at("service:realdebrid", t0 + Duration::from_secs(10)),
            "second failure within window must trip breaker"
        );
        assert!(
            !tracker.is_unhealthy_at(
                "service:realdebrid",
                t0 + Duration::from_secs(5) + COOLDOWN_TTL + Duration::from_secs(1)
            ),
            "breaker must expire after cooldown TTL"
        );

        tracker.record_success("service:realdebrid");
        assert!(
            !tracker
                .is_unhealthy_at("service:realdebrid", t0 + Duration::from_secs(10))
        );
    }

    #[test]
    fn demote_unhealthy_streams_preserves_order_and_puts_healthy_first() {
        let tracker = ServiceHealthTracker::new();
        let t0 = Instant::now();
        tracker.record_failure_at("service:realdebrid", t0);
        tracker.record_failure_at("service:realdebrid", t0 + Duration::from_secs(1));

        let make_stream = |title: &str, service: &str| db::Media {
            id: uuid::Uuid::new_v4(),
            title: title.to_string(),
            kind: db::MediaKind::Stream,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http(
                    "https://cdn.example/video.mkv",
                ),
                service_id: Some(service.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let mut streams = vec![
            make_stream("RD 1", "realdebrid"),
            make_stream("RD 2", "realdebrid"),
            make_stream("TB 1", "torbox"),
            make_stream("AD 1", "alldebrid"),
        ];
        demote_unhealthy_streams_at(
            &mut streams,
            &tracker,
            t0 + Duration::from_secs(2),
        );
        let titles: Vec<_> = streams
            .iter()
            .map(|s| {
                s.title
                    .as_str()
            })
            .collect();
        assert_eq!(titles, vec!["TB 1", "AD 1", "RD 1", "RD 2"]);
    }
}
