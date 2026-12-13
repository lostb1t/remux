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
use std::{collections::HashMap, future::Future, sync::LazyLock, time::Duration};
use uuid::Uuid;

use crate::{keyed_lock::KeyedLock, playback::hls_master};

/// A playlist is a few kilobytes; a megabyte is already generous.
pub(crate) const PLAYLIST_MAX_BYTES: usize = 1024 * 1024;
/// A WebVTT segment is small; 4 MB covers long cue windows.
pub(crate) const SEGMENT_MAX_BYTES: usize = 4 * 1024 * 1024;
/// How many upstream requests may run at once (a master fetch is one).
const MAX_CONCURRENT_FETCHES: usize = 4;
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
        .build()
        .expect("failed to build HLS client")
});

/// Bounds the upstream connections a channel's burst can open.
static FETCH_PERMITS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES));

/// One lock per cache key, so a miss is fetched once, not once per waiter.
static CACHE_LOCKS: KeyedLock<String> = KeyedLock::new();

/// Whether two URLs share scheme, host and port: the only case in which a
/// credential meant for one may be sent to the other.
pub(crate) fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// An upstream HLS source: the URL Remux was given, and the headers only
/// that origin may receive.
#[derive(Debug, Clone)]
pub(crate) struct HlsUpstream {
    master: url::Url,
    request_headers: HashMap<String, String>,
}

impl HlsUpstream {
    pub(crate) fn new(
        master_url: &str,
        request_headers: HashMap<String, String>,
    ) -> Option<Self> {
        Some(Self {
            master: url::Url::parse(master_url).ok()?,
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

    /// A GET of `target`, capped at `max_bytes`. The returned URL is the one
    /// that answered after redirects, which relative references in the body
    /// must be resolved against.
    pub(crate) async fn get(
        &self,
        target: &url::Url,
        max_bytes: usize,
    ) -> Result<HlsDocument> {
        let _permit = FETCH_PERMITS
            .acquire()
            .await
            .map_err(|_| anyhow!("HLS fetch limiter closed"))?;
        let mut request = CLIENT.get(target.clone());
        if let Some(headers) = self.headers_for(target) {
            for (name, value) in headers {
                request = request.header(name.as_str(), value.as_str());
            }
        }
        let response = request
            .send()
            .await
            .map_err(|e| anyhow!("playlist request failed: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("upstream status {status}"));
        }
        let url = response
            .url()
            .clone();
        let body = read_capped(response, max_bytes).await?;
        Ok(HlsDocument { body, url })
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
    cached(store, key, MASTER_TTL, || async {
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
/// The stored type is `Option<T>` so a failure is a cache entry too, not a
/// miss: callers get `None` without touching the upstream again.
pub(crate) async fn cached<T, F, Fut>(
    store: &remux_utils::Store,
    key: String,
    ttl: Duration,
    fetch: F,
) -> Option<T>
where
    T: Clone + Send + Sync + 'static,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    if let Some(entry) = store.get::<Option<T>>(key.clone()) {
        return entry
            .as_ref()
            .clone();
    }
    let _guard = CACHE_LOCKS
        .lock(key.clone())
        .await;
    if let Some(entry) = store.get::<Option<T>>(key.clone()) {
        return entry
            .as_ref()
            .clone();
    }
    let value = fetch().await;
    store.save(
        key,
        value.clone(),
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
