//! Fetching HLS documents (master, media playlists, segments) from an
//! upstream source, with the source's credentials.
//!
//! Two rules are enforced here because a playlist is untrusted input that
//! carries the source's token in its query string:
//!
//! - request headers (cookies, authorization) are only sent to the source's
//!   own origin, never to a host a playlist names;
//! - bodies are capped, so a hostile or broken origin cannot make the server
//!   buffer an unbounded response.
//!
//! Reads are also cached and single-flighted per key: a live channel polls the
//! same playlists from several players at once, and a segment is requested by
//! every player that seeks back into the window.

use anyhow::{Result, anyhow};
use std::{
    collections::HashMap,
    future::Future,
    net::IpAddr,
    sync::{Arc, LazyLock},
    time::Duration,
};
use uuid::Uuid;

use crate::{
    keyed_lock::KeyedLock,
    playback::hls_master::{self, same_origin},
};

/// A playlist is a few kilobytes; a megabyte is already generous.
pub(crate) const PLAYLIST_MAX_BYTES: usize = 1024 * 1024;
/// A WebVTT segment is small; 4 MB covers long cue windows.
pub(crate) const SEGMENT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// How many upstream requests may run at once (a master fetch is one).
/// Generous enough that a burst of segment reads cannot starve the master or
/// playlist read they depend on.
const MAX_CONCURRENT_FETCHES: usize = 8;
/// A request waits at most this long for a fetch slot, then fails (and is
/// negatively cached) instead of piling up.
const FETCH_PERMIT_TIMEOUT: Duration = Duration::from_secs(5);
/// A master changes rarely; its renditions are re-read on this schedule.
const MASTER_TTL: Duration = Duration::from_secs(10 * 60);
/// A live media playlist moves with its target duration; a few seconds of
/// reuse keeps a burst of segment requests to one read.
pub(crate) const PLAYLIST_TTL: Duration = Duration::from_secs(4);
/// Segments are immutable once written.
pub(crate) const SEGMENT_TTL: Duration = Duration::from_secs(60);
/// Failures (and unreadable playlists) are not retried on every request.
pub(crate) const NEGATIVE_TTL: Duration = Duration::from_secs(15);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        // Redirects are followed by hand: reqwest would copy the
        // token-bearing URL into a Referer and replay headers across origins.
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .build()
        .expect("failed to build HLS client")
});

/// Redirect hops a playlist may take before it is refused.
const MAX_REDIRECTS: usize = 5;

/// Bounds the upstream connections a channel's burst can open.
static FETCH_PERMITS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES));

/// One lock per cache key, so a miss is fetched once, not once per waiter.
static CACHE_LOCKS: KeyedLock<String> = KeyedLock::new();

/// An upstream HLS source: the URL Remux was given, and the headers only
/// that origin may receive.
#[derive(Clone)]
pub(crate) struct HlsUpstream {
    master: url::Url,
    request_headers: HashMap<String, String>,
}

impl std::fmt::Debug for HlsUpstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsUpstream")
            .field(
                "master",
                &crate::playback::probe::redact_url(
                    self.master
                        .as_str(),
                ),
            )
            .field(
                "request_headers",
                &self
                    .request_headers
                    .len(),
            )
            .finish()
    }
}

/// Whether `target` may be fetched on behalf of `source`.
///
/// The source's own host is always allowed (an IPTV relay is internal by
/// design). Another host may not point at this machine or a cloud metadata
/// endpoint: loopback, link-local (169.254.169.254), unspecified and
/// multicast addresses are refused, as are names that only mean localhost or
/// metadata. Private ranges stay allowed - self-hosted IPTV lives there - but
/// a hostname is resolved and every address it resolves to is checked, so a
/// public name cannot smuggle a request to loopback. A name that does not
/// resolve is refused: the fetch would fail anyway, and allowing it would make
/// a resolution failure a way around the check. The connection resolves the
/// name again, so a record that changes between check and connect (DNS
/// rebinding) is not fully ruled out; pinning would need a custom resolver.
async fn host_allowed(source: &url::Url, target: &url::Url) -> bool {
    if !matches!(target.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = target.host_str() else {
        return false;
    };
    let source_host = source
        .host_str()
        .unwrap_or_default();
    if hosts_equal(source_host, host) {
        return true;
    }
    if is_local_alias(host) {
        return false;
    }
    let target_port = target
        .port_or_known_default()
        .unwrap_or(80);
    let target_ips = resolve_ips(host, target_port).await;
    if target_ips.is_empty() {
        return false;
    }
    if target_ips
        .iter()
        .all(|ip| !ip_is_never_a_media_source(*ip))
    {
        return true;
    }
    // A target resolving to a never-a-media address is only allowed when the
    // source itself resolves there too: a local relay redirecting between
    // its own loopback and LAN addresses is legitimate, a playlist pointing
    // at this machine's loopback is not. The source lookup only happens in
    // that case.
    let source_port = source
        .port_or_known_default()
        .unwrap_or(80);
    let source_ips = if is_local_alias(source_host) || host_is_ip_literal(source_host) {
        Vec::new()
    } else {
        resolve_ips(source_host, source_port).await
    };
    target_ips
        .iter()
        .all(|ip| !ip_is_never_a_media_source(*ip) || source_ips.contains(ip))
}

/// Host comparison that ignores case and a trailing root dot (`localhost.`
/// is `localhost`).
fn hosts_equal(a: &str, b: &str) -> bool {
    a.trim_end_matches('.')
        .eq_ignore_ascii_case(b.trim_end_matches('.'))
}

/// Names that only ever mean this machine or a metadata service.
fn is_local_alias(host: &str) -> bool {
    let host = host
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "metadata"
        || host == "metadata.google.internal"
}

/// Whether the host is an IP literal, for which no lookup is needed.
fn host_is_ip_literal(host: &str) -> bool {
    host.parse::<std::net::IpAddr>()
        .is_ok()
        || host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .is_some_and(|host| {
                host.parse::<std::net::IpAddr>()
                    .is_ok()
            })
}

/// Every address `host` resolves to (the literal itself for an IP).
async fn resolve_ips(host: &str, port: u16) -> Vec<IpAddr> {
    // `Url::host_str` keeps an IPv6 literal's brackets.
    let bare = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return vec![ip];
    }
    tokio::net::lookup_host((host.trim_end_matches('.'), port))
        .await
        .map(|addrs| {
            addrs
                .map(|addr| addr.ip())
                .collect()
        })
        .unwrap_or_default()
}

/// Addresses that are never a media source: loopback, link-local,
/// unspecified, multicast (and IPv6 unique-local / link-local ranges).
fn ip_is_never_a_media_source(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fe80::/10
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                // fc00::/7
                || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// A non-success HTTP status from an upstream read, kept typed instead of a
/// bare message so callers can tell a fragment the live window has dropped
/// (404/410) from a retryable failure (5xx, network).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UpstreamStatus(pub http::StatusCode);

impl UpstreamStatus {
    /// Whether the upstream no longer has the document at all: an expired
    /// live window answers 404 (or 410), and the fragment cannot come back.
    pub(crate) fn is_gone(self) -> bool {
        matches!(self.0, http::StatusCode::NOT_FOUND | http::StatusCode::GONE)
    }
}

impl std::fmt::Display for UpstreamStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "upstream status {}", self.0)
    }
}

impl std::error::Error for UpstreamStatus {}

/// The upstream status behind an error from [`HlsUpstream::get`], if the
/// failure was an HTTP status rather than a network or parsing error.
pub(crate) fn upstream_status(error: &anyhow::Error) -> Option<UpstreamStatus> {
    error
        .downcast_ref::<UpstreamStatus>()
        .copied()
}

impl HlsUpstream {
    pub(crate) fn new(
        master_url: &str,
        request_headers: HashMap<String, String>,
    ) -> Option<Self> {
        let master = url::Url::parse(master_url).ok()?;
        matches!(master.scheme(), "http" | "https").then_some(Self {
            master,
            request_headers,
        })
    }

    pub(crate) fn master_url(&self) -> &url::Url {
        &self.master
    }

    /// The headers to send to `target`: the source's own only when it is on
    /// the source's origin. A playlist may name any host; it must not receive
    /// the source's cookies or token.
    fn headers_for(&self, target: &url::Url) -> Option<&HashMap<String, String>> {
        (same_origin(&self.master, target)
            && !self
                .request_headers
                .is_empty())
        .then_some(&self.request_headers)
    }

    /// A GET of `target`, capped at `max_bytes`. Redirects are followed by
    /// hand, so each hop is checked against [`host_allowed`] and gets only the
    /// headers its own origin is entitled to. The returned URL is the one
    /// that answered, which relative references in the body must be resolved
    /// against.
    pub(crate) async fn get(
        &self,
        target: &url::Url,
        max_bytes: usize,
    ) -> Result<HlsDocument> {
        let _permit =
            tokio::time::timeout(FETCH_PERMIT_TIMEOUT, FETCH_PERMITS.acquire())
                .await
                .map_err(|_| anyhow!("HLS fetch limiter timed out"))?
                .map_err(|_| anyhow!("HLS fetch limiter closed"))?;
        let mut url = target.clone();
        for _ in 0..=MAX_REDIRECTS {
            if !host_allowed(&self.master, &url).await {
                return Err(anyhow!("upstream host is not allowed"));
            }
            let mut request = CLIENT.get(url.clone());
            if let Some(headers) = self.headers_for(&url) {
                for (name, value) in headers {
                    request = request.header(name.as_str(), value.as_str());
                }
            }
            let response = request
                .send()
                .await
                .map_err(|e| anyhow!("playlist request failed: {e}"))?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(http::header::LOCATION)
                    .and_then(|value| {
                        value
                            .to_str()
                            .ok()
                    })
                    .ok_or_else(|| anyhow!("upstream redirect has no location"))?;
                url = url
                    .join(location)
                    .map_err(|e| anyhow!("upstream redirect is invalid: {e}"))?;
                continue;
            }
            if !status.is_success() {
                return Err(UpstreamStatus(status).into());
            }
            let body = read_capped(response, max_bytes).await?;
            return Ok(HlsDocument { body, url });
        }
        Err(anyhow!("upstream redirected too many times"))
    }

    /// [`Self::get`] for a playlist, as text with a leading BOM removed.
    pub(crate) async fn get_text(
        &self,
        target: &url::Url,
        max_bytes: usize,
    ) -> Result<(String, url::Url)> {
        let document = self
            .get(target, max_bytes)
            .await?;
        let text = String::from_utf8_lossy(&document.body)
            .trim_start_matches('\u{feff}')
            .to_string();
        Ok((text, document.url))
    }
}

pub(crate) struct HlsDocument {
    pub body: Vec<u8>,
    pub url: url::Url,
}

async fn read_capped(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(anyhow!("upstream body exceeds {max_bytes} bytes"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| anyhow!("reading upstream body: {e}"))?
    {
        if body.len() + chunk.len() > max_bytes {
            return Err(anyhow!("upstream body exceeds {max_bytes} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A master playlist as read once: where it finally lives, and its subtitle
/// renditions (whose URIs are relative to `url`).
#[derive(Debug, Clone)]
pub(crate) struct MasterPlaylist {
    pub url: url::Url,
    pub renditions: Vec<hls_master::SubtitleRendition>,
}

fn master_key(source_id: Uuid, upstream: &HlsUpstream) -> String {
    format!("hls-master:{}:{}", source_id, upstream.master_url())
}

/// The source's subtitle renditions, read from its master at most once per
/// [`MASTER_TTL`] (and once concurrently: waiters share the read).
///
/// `None` when the master cannot be read; that failure is remembered for
/// [`NEGATIVE_TTL`] so a dead channel is not retried per request. A master
/// without renditions caches an empty list, which is just as valid.
pub(crate) async fn master_playlist(
    store: &remux_utils::Store,
    source_id: Uuid,
    upstream: &HlsUpstream,
) -> Option<MasterPlaylist> {
    let key = master_key(source_id, upstream);
    cached(store, key, MASTER_TTL, |_| 1, || async {
        match upstream
            .get_text(upstream.master_url(), PLAYLIST_MAX_BYTES)
            .await
        {
            Ok((text, url)) => Some(MasterPlaylist {
                url,
                renditions: hls_master::subtitle_renditions(&text),
            }),
            Err(error) => {
                tracing::debug!(
                    error = %crate::playback::probe::redact_urls_in(&error.to_string()),
                    "could not read the HLS master"
                );
                None
            }
        }
    })
    .await
    .map(|master| (*master).clone())
}

/// Drop every cached master, so a test can change what the upstream serves.
#[cfg(test)]
pub(crate) fn clear_master_cache(store: &remux_utils::Store) {
    for key in store.scan_keys("hls-master:") {
        store.delete(key);
    }
}

/// `store`'s value for `key`, or `fetch`'s (single-flighted, and cached with
/// `ttl`, or [`NEGATIVE_TTL`] for a `None`).
///
/// The stored type is `Option<Arc<T>>` so a failure is a cache entry too, not
/// a miss, and a hit - even of a multi-megabyte segment - is a refcount bump
/// rather than a copy. `weight` sizes the entry against the store's budget.
pub(crate) async fn cached<T, F, Fut>(
    store: &remux_utils::Store,
    key: String,
    ttl: Duration,
    weight: impl Fn(&T) -> u32,
    fetch: F,
) -> Option<Arc<T>>
where
    T: Send + Sync + 'static,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    if let Some(entry) = store.get::<Option<Arc<T>>>(key.clone()) {
        return entry
            .as_ref()
            .clone();
    }
    let _guard = CACHE_LOCKS
        .lock(key.clone())
        .await;
    if let Some(entry) = store.get::<Option<Arc<T>>>(key.clone()) {
        return entry
            .as_ref()
            .clone();
    }
    let value = fetch()
        .await
        .map(Arc::new);
    let entry_weight = value
        .as_ref()
        .map_or(1, |value| weight(value));
    store.save_with_weight(
        key,
        value.clone(),
        entry_weight,
        if value.is_some() { ttl } else { NEGATIVE_TTL },
    );
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> url::Url {
        url::Url::parse(value).unwrap()
    }

    #[tokio::test]
    async fn host_policy_allows_private_ranges_but_refuses_never_media_sources() {
        let source = url("http://provider.example/master.m3u8?token=x");
        for allowed in [
            "http://192.168.1.5/seg.ts",
            "http://10.0.0.2/seg.ts",
            "http://100.64.0.5/seg.ts",
            "http://8.8.8.8/seg.ts",
            "http://provider.example/variant.m3u8",
        ] {
            assert!(host_allowed(&source, &url(allowed)).await, "{allowed}");
        }
        for refused in [
            "http://127.0.0.1/x",
            "http://169.254.169.254/x",
            "http://239.1.1.1/x",
            "http://0.0.0.0/x",
            "http://[::1]/x",
            "http://[fe80::1]/x",
            "http://localhost/x",
            "http://localhost./x",
            "http://LOCALHOST/x",
            "http://metadata.google.internal/x",
            "ftp://provider.example/x",
        ] {
            assert!(!host_allowed(&source, &url(refused)).await, "{refused}");
        }
    }

    #[test]
    fn an_origin_is_scheme_host_and_port() {
        assert!(same_origin(
            &url("http://captiond:9192/a"),
            &url("http://captiond:9192/b?token=x")
        ));
        assert!(same_origin(
            &url("https://cdn.example/a"),
            &url("https://cdn.example:443/b")
        ));
        assert!(!same_origin(
            &url("http://captiond:9192/a"),
            &url("http://captiond:9193/a")
        ));
        assert!(!same_origin(
            &url("http://captiond:9192/a"),
            &url("https://captiond:9192/a")
        ));
        assert!(!same_origin(
            &url("http://captiond:9192/a"),
            &url("http://evil.example/a")
        ));
    }

    #[test]
    fn credentials_only_go_to_the_sources_origin() {
        let upstream = HlsUpstream::new(
            "http://captiond:9192/hls/1/master.m3u8?token=t",
            HashMap::from([("Authorization".to_string(), "Bearer x".to_string())]),
        )
        .unwrap();
        assert!(
            upstream
                .headers_for(&url("http://captiond:9192/hls/1/subs.m3u8"))
                .is_some()
        );
        assert!(
            upstream
                .headers_for(&url("https://cdn.example/subs.m3u8"))
                .is_none()
        );
        assert!(
            upstream
                .headers_for(&url("http://captiond:9193/subs.m3u8"))
                .is_none()
        );
    }

    /// The source's URL and headers carry credentials; its Debug form must not.
    #[test]
    fn debug_does_not_print_credentials() {
        let upstream = HlsUpstream::new(
            "http://captiond:9192/master.m3u8?token=s3cret",
            HashMap::from([("Authorization".to_string(), "Bearer x".to_string())]),
        )
        .unwrap();
        let debug = format!("{upstream:?}");
        assert!(!debug.contains("s3cret"), "{debug}");
        assert!(!debug.contains("Bearer"), "{debug}");
    }

    /// A source with no request headers never sends any, same origin or not.
    #[test]
    fn no_headers_means_nothing_to_forward() {
        let upstream =
            HlsUpstream::new("http://captiond:9192/master.m3u8", HashMap::new())
                .unwrap();
        assert!(
            upstream
                .headers_for(&url("http://captiond:9192/subs.m3u8"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_body_over_the_cap_is_rejected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().fallback(|| async { vec![b'x'; 4096] });
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let upstream =
            HlsUpstream::new(&format!("http://{addr}/playlist"), HashMap::new())
                .unwrap();
        let target = upstream
            .master_url()
            .clone();
        assert!(
            upstream
                .get(&target, 1024)
                .await
                .is_err()
        );
        let document = upstream
            .get(&target, 8192)
            .await
            .unwrap();
        assert_eq!(
            document
                .body
                .len(),
            4096
        );
    }

    /// A redirect is followed, and relative references in the body must be
    /// resolved against where it finally answered.
    #[tokio::test]
    async fn the_final_url_is_returned_after_a_redirect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new()
                .route(
                    "/start",
                    axum::routing::get(|| async {
                        axum::response::Redirect::temporary("/real/master.m3u8")
                    }),
                )
                .route(
                    "/real/master.m3u8",
                    axum::routing::get(|| async { "#EXTM3U\n" }),
                );
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let upstream =
            HlsUpstream::new(&format!("http://{addr}/start"), HashMap::new()).unwrap();
        let target = upstream
            .master_url()
            .clone();
        let (_, url) = upstream
            .get_text(&target, PLAYLIST_MAX_BYTES)
            .await
            .unwrap();
        assert_eq!(url.path(), "/real/master.m3u8");
    }

    #[test]
    fn only_http_sources_are_accepted() {
        assert!(HlsUpstream::new("ftp://host/x", HashMap::new()).is_none());
        assert!(HlsUpstream::new("file:///tmp/x", HashMap::new()).is_none());
        assert!(HlsUpstream::new("http://host/x", HashMap::new()).is_some());
    }

    /// A redirect to another origin is followed, but the source's headers are
    /// not replayed there (the port makes it a different origin here).
    #[tokio::test]
    async fn redirects_do_not_carry_credentials_to_another_origin() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let saw_authorization = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let target_addr = listener
            .local_addr()
            .unwrap();
        let flag = saw_authorization.clone();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/subs.m3u8",
                axum::routing::get(move |headers: http::HeaderMap| {
                    let flag = flag.clone();
                    async move {
                        if headers.contains_key(http::header::AUTHORIZATION) {
                            flag.store(true, Ordering::SeqCst);
                        }
                        "#EXTM3U\n"
                    }
                }),
            );
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let target = format!("http://{target_addr}/subs.m3u8");
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/master.m3u8",
                axum::routing::get(move || {
                    let target = target.clone();
                    async move { axum::response::Redirect::temporary(&target) }
                }),
            );
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let upstream = HlsUpstream::new(
            &format!("http://{addr}/master.m3u8"),
            HashMap::from([("Authorization".to_string(), "Bearer x".to_string())]),
        )
        .unwrap();
        let target = upstream
            .master_url()
            .clone();
        let (text, url) = upstream
            .get_text(&target, PLAYLIST_MAX_BYTES)
            .await
            .unwrap();
        assert_eq!(text, "#EXTM3U\n");
        assert_eq!(url.port(), Some(target_addr.port()));
        assert!(!saw_authorization.load(Ordering::SeqCst));
    }

    /// A playlist cannot redirect the server to a metadata endpoint.
    #[tokio::test]
    async fn a_redirect_to_a_metadata_address_is_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/master.m3u8",
                axum::routing::get(|| async {
                    axum::response::Redirect::temporary(
                        "http://169.254.169.254/latest/meta-data",
                    )
                }),
            );
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let upstream =
            HlsUpstream::new(&format!("http://{addr}/master.m3u8"), HashMap::new())
                .unwrap();
        let target = upstream
            .master_url()
            .clone();
        let error = upstream
            .get_text(&target, PLAYLIST_MAX_BYTES)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not allowed"),
            "{error}"
        );
    }

    /// A burst of misses shares one upstream read, and a failure is cached
    /// so the next call does not try again.
    #[tokio::test]
    async fn misses_are_single_flighted_and_failures_negatively_cached() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let gets = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let counter = gets.clone();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/master.m3u8",
                axum::routing::get(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",URI=\"subs.m3u8\"\n\
                         #EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n"
                    }
                }),
            );
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let upstream =
            HlsUpstream::new(&format!("http://{addr}/master.m3u8"), HashMap::new())
                .unwrap();
        let store = remux_utils::Store::new(64);
        let source = Uuid::new_v4();
        let (a, b) = tokio::join!(
            master_playlist(&store, source, &upstream),
            master_playlist(&store, source, &upstream)
        );
        assert_eq!(gets.load(Ordering::SeqCst), 1);
        assert_eq!(
            a.unwrap()
                .renditions
                .len(),
            1
        );
        assert_eq!(
            b.unwrap()
                .renditions
                .len(),
            1
        );

        // A URL that answers 500 is remembered as a failure.
        let counter = gets.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/master.m3u8",
                axum::routing::get(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        (http::StatusCode::INTERNAL_SERVER_ERROR, "")
                    }
                }),
            );
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let upstream =
            HlsUpstream::new(&format!("http://{addr}/master.m3u8"), HashMap::new())
                .unwrap();
        let source = Uuid::new_v4();
        assert!(
            master_playlist(&store, source, &upstream)
                .await
                .is_none()
        );
        assert!(
            master_playlist(&store, source, &upstream)
                .await
                .is_none()
        );
        assert_eq!(gets.load(Ordering::SeqCst), 2);
    }
}
