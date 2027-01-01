use crate::ResultExt;
use async_trait::async_trait;
use axum::{body::Body, http::HeaderMap, response::Response};
use axum_anyhow::ApiResult as Result;
use futures_util::{StreamExt, TryStreamExt};
use nutype::nutype;
use std::{io, path::PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::{ReaderStream, StreamReader};
use uuid::Uuid;

use crate::AppState;

/// A BitTorrent tracker announce URL with a supported scheme and host. UDP
/// trackers may omit a path, while HTTP trackers must name an announce path.
/// Unrelated addon `sources` entries are rejected.
#[nutype(
    validate(predicate = is_tracker_url),
    derive(Clone, Debug, PartialEq, Eq, Hash, AsRef, Serialize, Deserialize)
)]
pub struct TrackerUrl(String);

/// Whether `s` is a usable HTTP(S) or UDP tracker URL.
pub fn is_tracker_url(s: &str) -> bool {
    let Ok(url) = url::Url::parse(s.trim()) else {
        return false;
    };
    if url
        .host_str()
        .is_none()
    {
        return false;
    }
    match url.scheme() {
        "udp" => url
            .port()
            .is_some(),
        "http" | "https" => {
            !url.path()
                .is_empty()
                && url.path() != "/"
        }
        _ => false,
    }
}

/// Whether `host` names an address only reachable from the network remux
/// itself runs on: a loopback/private/link-local/CGNAT IP, a bare
/// single-label hostname (Docker Compose/Kubernetes service names), or a
/// well-known internal-only suffix (`.local`, `.internal`, `.lan`, …).
/// Used to catch stream URLs an addon resolved from inside its own container
/// that a client elsewhere on the network could never reach.
pub fn is_internal_host(host: &str) -> bool {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return is_internal_ip(ip);
    }
    let host = host.trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if !host.contains('.') {
        return true;
    }
    matches!(
        host.rsplit('.')
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some(
            "local"
                | "internal"
                | "lan"
                | "home"
                | "docker"
                | "test"
                | "invalid"
                | "localdomain"
                | "localhost"
        )
    )
}

fn is_internal_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || is_cgnat_v4(v4)
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || is_unique_local_v6(v6)
                || is_link_local_v6(v6)
        }
    }
}

/// 100.64.0.0/10, the carrier-grade NAT range Docker/Tailscale sometimes use.
fn is_cgnat_v4(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000
}

fn is_unique_local_v6(v6: std::net::Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_link_local_v6(v6: std::net::Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod internal_host_tests {
    use super::is_internal_host;

    #[test]
    fn flags_private_and_loopback_ips() {
        assert!(is_internal_host("127.0.0.1"));
        assert!(is_internal_host("192.168.1.50"));
        assert!(is_internal_host("10.0.10.66"));
        assert!(is_internal_host("172.17.0.2"));
        assert!(is_internal_host("169.254.1.1"));
        assert!(is_internal_host("100.64.0.5"));
        assert!(is_internal_host("::1"));
        assert!(is_internal_host("fc00::1"));
        assert!(is_internal_host("fe80::1"));
    }

    #[test]
    fn flags_bare_and_internal_suffixed_hostnames() {
        assert!(is_internal_host("aiostreams"));
        assert!(is_internal_host("localhost"));
        assert!(is_internal_host("myaddon.local"));
        assert!(is_internal_host("service.internal"));
        assert!(is_internal_host("box.lan"));
        assert!(is_internal_host("service.localhost"));
    }

    #[test]
    fn allows_public_ips_and_domains() {
        assert!(!is_internal_host("8.8.8.8"));
        assert!(!is_internal_host("example.com"));
        assert!(!is_internal_host("stream.example.co.uk"));
        assert!(!is_internal_host("aiostreams.example.com"));
    }
}

fn deserialize_tracker_urls<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<TrackerUrl>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = <Vec<String> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(values
        .into_iter()
        .filter_map(|value| TrackerUrl::try_new(value).ok())
        .collect())
}

/// Typed representation of how a stream is accessed (transport mechanism).
///
/// Each variant maps to a [`StreamSource`] implementation via [`into_source`],
/// or for addon-owned streams, to the addon's [`AddonKind::serve_stream`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum StreamDescriptor {
    Http {
        url: String,
        /// HTTP request headers to send when fetching this stream.
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        request_headers: std::collections::HashMap<String, String>,
        /// HTTP response headers to forward to the client.
        #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
        response_headers: std::collections::HashMap<String, String>,
    },
    Local(PathBuf),
    Rtsp {
        url: String,
    },
    Torrent {
        info_hash: String,
        /// Filename hint for multi-file torrents (matched by name).
        file_hint: Option<String>,
        /// Direct file index within the torrent (takes precedence over file_hint).
        file_idx: Option<usize>,
        /// Tracker announce URLs (populated from the stream's `sources`).
        #[serde(default, deserialize_with = "deserialize_tracker_urls")]
        trackers: Vec<TrackerUrl>,
    },
    Opendal {
        addon_id: Uuid,
        path: String,
    },
}

impl Default for StreamDescriptor {
    fn default() -> Self {
        Self::Http {
            url: String::new(),
            request_headers: Default::default(),
            response_headers: Default::default(),
        }
    }
}

impl StreamDescriptor {
    /// True only for a genuine on-disk file — reading it costs nothing beyond
    /// local disk I/O. Every other variant (`Http`/`Rtsp`/`Torrent`/`Opendal`)
    /// means network I/O of some form, even when proxied through our own
    /// stream endpoint. Used to gate operations that are cheap for local files
    /// but expensive (a full remote read) for anything else — e.g. on-demand
    /// subtitle extraction.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    pub fn http(url: impl Into<String>) -> Self {
        Self::Http {
            url: url.into(),
            request_headers: Default::default(),
            response_headers: Default::default(),
        }
    }

    pub fn rtsp(url: impl Into<String>) -> Self {
        Self::Rtsp { url: url.into() }
    }

    /// The URL of an HTTP source a client can open itself: on a host it can
    /// reach, needing no request headers only we would send.
    pub fn client_reachable_url(&self) -> Option<&str> {
        let Self::Http {
            url,
            request_headers,
            ..
        } = self
        else {
            return None;
        };
        if !request_headers.is_empty() {
            return None;
        }
        url::Url::parse(url)
            .ok()?
            .host_str()
            .is_some_and(|host| !is_internal_host(host))
            .then_some(url.as_str())
    }

    /// The `-headers` value ffprobe expects (`"Name: value\r\n"` lines) for a
    /// stream whose upstream needs request headers. `None` when there are no
    /// headers to send, so a plain HTTP source still probes with the URL alone.
    pub fn request_headers_string(&self) -> Option<String> {
        let Self::Http {
            request_headers, ..
        } = self
        else {
            return None;
        };
        if request_headers.is_empty() {
            return None;
        }
        let mut headers = String::new();
        for (name, value) in request_headers {
            headers.push_str(name);
            headers.push_str(": ");
            headers.push_str(value);
            headers.push_str("\r\n");
        }
        Some(headers)
    }

    /// The URL of an HLS playlist a client can open itself: an `.m3u8` it can
    /// reach (see `client_reachable_url`). A live master playlist ffmpeg
    /// refuses by mistake is handed to the client this way (see
    /// `is_rejected_master_playlist`).
    pub fn passthrough_hls_url(&self) -> Option<&str> {
        self.client_reachable_url()
            .filter(|url| {
                url::Url::parse(url).is_ok_and(|parsed| {
                    parsed
                        .path()
                        .to_ascii_lowercase()
                        .ends_with(".m3u8")
                })
            })
    }

    /// Input URL/path for ffprobe and ffmpeg (server-side tools).
    /// `Local` → raw filesystem path. `Http` → URL as-is.
    /// `Torrent`/`Opendal` → our stream proxy, which resolves them on demand.
    pub fn server_input(&self, media_id: Uuid, port: u16) -> String {
        match self {
            Self::Http { url, .. } | Self::Rtsp { url } => url.clone(),
            Self::Local(path) => path
                .to_string_lossy()
                .into_owned(),
            Self::Torrent { .. } | Self::Opendal { .. } => proxy_link(media_id, port),
        }
    }

    /// The raw HTTP URL for `Http` variants, or `None` for everything else.
    pub fn as_http_url(&self) -> Option<&str> {
        match self {
            Self::Http { url, .. } => Some(url),
            _ => None,
        }
    }

    /// If this descriptor is owned by an addon (needs its credentials/config to
    /// serve), return the addon's ID so the endpoint can dispatch to
    /// `AddonKind::serve_stream` instead of `into_source`.
    pub fn addon_id(&self) -> Option<Uuid> {
        match self {
            Self::Opendal { addon_id, .. } => Some(*addon_id),
            _ => None,
        }
    }

    /// Returns `false` for HTTP streams whose ranged GET gets no response,
    /// returns 4xx/5xx, lands on an AIOStreams error clip, or starts with an
    /// archive signature; body-read errors leave the stream alive. Non-HTTP
    /// variants return `true`.
    pub async fn is_alive(&self) -> bool {
        self.availability()
            .await
            .unwrap_or(false)
    }

    /// The check behind [`Self::is_alive`]: `None` when the ranged GET times
    /// out, as a slow debrid resolve does, rather than answering as gone. A
    /// host that never accepts the connection is gone.
    pub(crate) async fn availability(&self) -> Option<bool> {
        let Self::Http {
            url,
            request_headers,
            ..
        } = self
        else {
            return Some(true);
        };
        let mut request = AVAILABILITY_CLIENT.get(url);
        for (key, value) in request_headers {
            request = request.header(key.as_str(), value.as_str());
        }
        request = request.header(http::header::RANGE, "bytes=0-7");

        let mut response = match request
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) if e.is_timeout() && !e.is_connect() => return None,
            Err(_) => return Some(false),
        };
        if response
            .status()
            .as_u16()
            >= 400
            || is_aiostreams_error_clip(response.url())
        {
            return Some(false);
        }

        // Read only until the magic-number prefix is available; servers that
        // ignore Range must not trigger a full download.
        let mut head = Vec::with_capacity(8);
        while head.len() < 8 {
            match response
                .chunk()
                .await
            {
                Ok(Some(chunk)) => head.extend_from_slice(&chunk),
                _ => break,
            }
        }
        Some(
            !ARCHIVE_MAGIC
                .iter()
                .any(|magic| head.starts_with(magic)),
        )
    }

    /// Whether this descriptor is an HTTP stream that resolves (directly or via
    /// redirect) to AIOStreams's `"downloading.mp4"` caching clip.
    pub(crate) async fn resolves_to_downloading_clip(&self) -> bool {
        let Self::Http {
            url,
            request_headers,
            ..
        } = self
        else {
            return false;
        };
        if let Ok(parsed) = reqwest::Url::parse(url)
            && is_aiostreams_downloading_clip(&parsed)
        {
            return true;
        }
        let mut request = AVAILABILITY_CLIENT.get(url);
        for (key, value) in request_headers {
            request = request.header(key.as_str(), value.as_str());
        }
        request = request.header(http::header::RANGE, "bytes=0-7");
        match request
            .send()
            .await
        {
            Ok(response) => {
                response
                    .status()
                    .is_success()
                    && is_aiostreams_downloading_clip(response.url())
            }
            Err(_) => false,
        }
    }

    /// Instantiate the runtime service for self-contained variants.
    /// Do **not** call this for `Opendal` — those must go through the addon.
    pub fn into_source(self) -> Box<dyn StreamSource> {
        match self {
            Self::Http {
                url,
                request_headers,
                response_headers,
            } => Box::new(HttpSource {
                url,
                request_headers,
                response_headers,
            }),
            Self::Local(path) => Box::new(LocalSource { path }),
            Self::Torrent {
                info_hash,
                file_hint,
                file_idx,
                trackers,
            } => Box::new(TorrentSource {
                info_hash,
                file_hint,
                file_idx,
                trackers,
            }),
            Self::Rtsp { .. } => {
                panic!("Rtsp descriptors must be served through the transcode path")
            }
            Self::Opendal { .. } => {
                panic!("Opendal descriptors must be served through their addon")
            }
        }
    }
}

/// Combined stream descriptor and provider metadata stored in `db::Media.stream_info`.
///
/// Replaces the old split between `db::Media.url` (transport) and
/// `db::Media.provider_info` (Stremio metadata). All addons populate whichever
/// fields they have; the rest are `None` / empty.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct StreamInfo {
    /// `#[serde(default)]` so deserializing a redacted `remux.provider_info`
    /// (see `to_public_json`, which strips this key before it reaches the
    /// API) doesn't fail — `device_profile.rs`'s `source_stream_info` round-trips
    /// that JSON back into a `StreamInfo` just to read `filename`.
    #[serde(default)]
    pub descriptor: StreamDescriptor,
    /// Filename from the provider (e.g. "Movie.2021.1080p.BluRay.mkv").
    /// Used for resolution matching during probe fallback.
    pub filename: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    /// Addon that produced this stream (stamped by the service layer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// UUID of the addon that produced this stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addon_id: Option<Uuid>,
    /// Lowercased service identifier from `streamData.service.id` (e.g. "real-debrid").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_id: Option<String>,
    /// Whether the upstream service confirmed this stream is cached. Missing
    /// metadata is not a cache hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_cached: Option<bool>,
    pub seeders: Option<i64>,
    pub size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_hash: Option<String>,
    pub duration: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitles: Vec<crate::sdks::stremio::Subtitle>,
    /// Audio languages the addon reports for the release (ISO 639-2/B codes,
    /// e.g. from AIOStreams' `parsedFile.languages`; `mul` when it says there
    /// is more audio than listed). Used by the stream-group audio language rule
    /// when the stream has no probe data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    /// Catchup URL template from M3U `catchup-source` attribute.
    /// `{utc}` / `{utcend}` placeholders are substituted at playback time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchup_source: Option<String>,
    /// Number of days of catchup available (`catchup-days` attribute).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchup_days: Option<i64>,
    /// Usenet NZB GUID (the `id` query param from the nzb_url). Used for RemuxDB matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usenet_guid: Option<String>,
    /// Usenet indexer name (e.g. "NZBgeek"). Used for RemuxDB matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usenet_indexer: Option<String>,
    /// Raw NZB URL (from AIOStreams streamData). Used for RemuxDB matching via indexer_guid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nzb_url: Option<String>,
    /// Binge group from `behaviorHints.bingeGroup` (e.g. "real-debrid|1080p").
    /// Used as part of the stable dedup key for HTTP streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binge_group: Option<String>,
    /// Upstream addon name from `streamData.addon` (e.g. "BB", "Comet").
    /// Used alongside `service_id` for the addon-level stream filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_addon: Option<String>,
    /// Torrent info-hash for the source release (from AIOStreams streamData).
    /// Stored independently of the descriptor so debrid Http streams can match and submit by hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_info_hash: Option<String>,
    /// File index within the torrent (from AIOStreams streamData).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent_file_idx: Option<i32>,
    /// Pre-probed codec/bitrate metadata from the addon.
    /// Extracted into `db::Media.probe_data` on conversion; not persisted here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_data: Option<crate::api::MediaSourceInfo>,
    /// Stremio `behaviorHints.notWebReady`: the URL is not meant to be opened
    /// directly by a client (it needs a proxy, headers, or a referer).
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_web_ready: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Compute the 64-bit OpenSubtitles hash for a local media file (`file_size` +
/// wrapping sum of little-endian 64-bit words in the first and last 64 KiB).
/// Returns `Ok(None)` when the file is smaller than 64 KiB.
pub fn compute_opensubtitles_hash(
    path: &std::path::Path,
) -> std::io::Result<Option<String>> {
    use std::io::{Read, Seek, SeekFrom};

    const CHUNK_SIZE: usize = 65_536;
    let mut file = std::fs::File::open(path)?;
    let file_size = file
        .metadata()?
        .len();
    if file_size < CHUNK_SIZE as u64 {
        return Ok(None);
    }

    let mut hash = file_size;
    let mut buf = vec![0u8; CHUNK_SIZE];

    file.read_exact(&mut buf)?;
    for chunk in buf.chunks_exact(8) {
        let word = u64::from_le_bytes(
            chunk
                .try_into()
                .expect("8-byte chunk"),
        );
        hash = hash.wrapping_add(word);
    }

    file.seek(SeekFrom::End(-(CHUNK_SIZE as i64)))?;
    file.read_exact(&mut buf)?;
    for chunk in buf.chunks_exact(8) {
        let word = u64::from_le_bytes(
            chunk
                .try_into()
                .expect("8-byte chunk"),
        );
        hash = hash.wrapping_add(word);
    }

    Ok(Some(format!("{hash:016x}")))
}

/// Sizes shown to three significant digits ("11.9 GB") are off by up to 1/200.
const LISTED_SIZE_PRECISION_DIVISOR: u64 = 200;
/// ±0.005 GiB: sizes shown in GiB to two decimals ("0.68 GB") are off by up to
/// half a step, which exceeds 1/200 below 1 GiB.
const LISTED_SIZE_ROUNDING_FLOOR: u64 = (1 << 30) / 200;

/// Whether two sizes of what should be the same file differ by more than a
/// listing's rounding can explain. Sizes under 1 MiB are placeholders, not
/// video files, and count as unknown, as does a missing size.
pub(crate) fn sizes_disagree(listed: Option<i64>, other: Option<i64>) -> bool {
    const PLAUSIBLE: i64 = 1 << 20;
    let (Some(a), Some(b)) = (
        listed.filter(|&s| s >= PLAUSIBLE),
        other.filter(|&s| s >= PLAUSIBLE),
    ) else {
        return false;
    };
    let tolerance = (a.max(b) as u64 / LISTED_SIZE_PRECISION_DIVISOR)
        .max(LISTED_SIZE_ROUNDING_FLOOR);
    a.abs_diff(b) > tolerance
}

impl StreamInfo {
    pub fn is_p2p(&self) -> bool {
        matches!(self.descriptor, StreamDescriptor::Torrent { .. })
    }

    /// Whether this stream represents an uncached debrid release (the debrid
    /// service does not hold it yet, so opening it may queue a download or
    /// serve a temporary caching clip).
    pub fn is_uncached_debrid(&self) -> bool {
        !self
            .descriptor
            .is_local()
            && !matches!(self.descriptor, StreamDescriptor::Opendal { .. })
            && self.service_cached != Some(true)
            && (self.service_cached == Some(false)
                || self
                    .service_id
                    .is_some())
    }

    /// True when the file is fetched as it is, with no service in between:
    /// not a torrent, not an NZB, and no debrid service named or reporting a
    /// cache state. Such a stream is as ready to play as a confirmed cache
    /// hit. Seeders or a torrent hash on an HTTP stream mean a torrent
    /// fetched through a service that didn't name itself, so they count as
    /// a service too. `usenet_indexer` doesn't: some addons fill it with the
    /// source of any stream, plain HTTP included. Also holds on the
    /// `to_public_json` view.
    pub fn is_direct(&self) -> bool {
        !self.is_p2p()
            && self
                .service_id
                .is_none()
            && self
                .service_cached
                .is_none()
            && self
                .seeders
                .is_none()
            && self
                .torrent_info_hash
                .is_none()
            && self
                .nzb_url
                .is_none()
            && self
                .usenet_guid
                .is_none()
    }

    /// The URL a client can open itself, or `None` when Stremio marked the
    /// stream `notWebReady`: those URLs are for a proxy, not the client.
    pub fn client_reachable_url(&self) -> Option<&str> {
        if self.not_web_ready {
            None
        } else {
            self.descriptor
                .client_reachable_url()
        }
    }

    pub fn passthrough_hls_url(&self) -> Option<&str> {
        if self.not_web_ready {
            None
        } else {
            self.descriptor
                .passthrough_hls_url()
        }
    }

    /// Redacted view for `remux.provider_info` in API responses. `descriptor`
    /// carries provider credentials (debrid keys in the URL, IPTV
    /// username/password, upstream request headers) that must never reach a
    /// non-admin client — no client reads it, the only consumer is
    /// `device_profile.rs` reading `filename` back out, which stays. A torrent
    /// keeps only its kind and info hash (trackers can carry passkeys), so
    /// ranking can tell it from a direct link. Internal
    /// persistence (`db::Media.stream_info`) uses `StreamInfo`'s own
    /// `Serialize` impl directly and keeps `descriptor` intact.
    pub fn to_public_json(&self) -> Option<serde_json::Value> {
        let mut value = serde_json::to_value(self).ok()?;
        if let Some(obj) = value.as_object_mut() {
            obj.remove("descriptor");
            if let StreamDescriptor::Torrent { info_hash, .. } = &self.descriptor {
                let torrent = StreamDescriptor::Torrent {
                    info_hash: info_hash.clone(),
                    file_hint: None,
                    file_idx: None,
                    trackers: Vec::new(),
                };
                obj.insert(
                    "descriptor".to_string(),
                    serde_json::to_value(torrent).ok()?,
                );
            }
        }
        Some(value)
    }

    /// Torrent identity used for RemuxDB lookup and submission.
    ///
    /// A `Torrent` descriptor is authoritative. Any other transport (notably a
    /// debrid `Http` stream) falls back to the identity preserved from
    /// AIOStreams `streamData.torrent`. `None` when the stream has no torrent
    /// identity at all.
    pub fn torrent_identity(&self) -> Option<(&str, Option<i32>)> {
        match &self.descriptor {
            StreamDescriptor::Torrent {
                info_hash,
                file_idx,
                ..
            } => Some((
                info_hash.as_str(),
                // Indices beyond i32 can't be represented in RemuxDB; treat as unknown.
                file_idx.and_then(|i| i32::try_from(i).ok()),
            )),
            _ => self
                .torrent_info_hash
                .as_deref()
                .map(|hash| (hash, self.torrent_file_idx)),
        }
    }

    /// Whether a probed file of `probed_size` bytes can't be the listed one,
    /// i.e. a resolver failover served another release. remux's own torrent
    /// engine never fails over to another release.
    pub fn is_other_file(&self, probed_size: Option<i64>) -> bool {
        let (Some(listed), Some(probed)) = (
            self.size
                .filter(|&s| s > 0),
            probed_size.filter(|&s| s > 0),
        ) else {
            return false;
        };
        let tolerance = (listed.max(probed) as u64 / LISTED_SIZE_PRECISION_DIVISOR)
            .max(LISTED_SIZE_ROUNDING_FLOOR);
        !self.is_p2p()
            && listed.abs_diff(probed) > tolerance
            && (probed > listed || !self.may_list_release())
    }

    /// NZBs and torrents without a file index may list the whole release,
    /// which no file in it can exceed.
    fn may_list_release(&self) -> bool {
        self.usenet_guid
            .is_some()
            || self
                .nzb_url
                .is_some()
            || matches!(self.torrent_identity(), Some((_, None)))
    }

    pub fn resolution_tag(&self) -> Option<String> {
        let src = self
            .filename
            .as_deref()
            .or(self
                .name
                .as_deref())?;
        crate::db::normalized_screen_size(&hunch::hunch(src), src)
    }
}

/// A runtime service that can serve stream bytes as an HTTP response.
///
/// Implemented by self-contained variants (`Http`, `Local`, `Torrent`).
/// Addon-owned variants (`Opendal`) are served through `AddonKind::serve_stream`.
#[async_trait]
pub trait StreamSource: Send + Sync {
    async fn serve(&self, state: &AppState, headers: &HeaderMap) -> Result<Response>;
}

static AVAILABILITY_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("failed to build availability client")
    });

/// Key for the `/stream/{id}` links this server hands to its own ffmpeg and
/// ffprobe (see [`StreamDescriptor::server_input`]). Random per run: those
/// links are used right away and never outlive the process.
static STREAM_LINK_KEY: std::sync::LazyLock<[u8; 32]> =
    std::sync::LazyLock::new(rand::random);

fn stream_link_mac(media_id: Uuid) -> hmac::Hmac<sha2::Sha256> {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&*STREAM_LINK_KEY)
        .expect("HMAC takes a key of any length");
    mac.update(media_id.as_bytes());
    mac
}

/// The transcoder's own input: a stream link from
/// [`StreamDescriptor::server_input`] asks the proxy for the Matroska lean
/// view ([`crate::mkv_lean`]). Any other input comes back unchanged.
pub(crate) fn lean_input(input: &str) -> std::borrow::Cow<'_, str> {
    let is_stream_link = input.starts_with("http://127.0.0.1:")
        && input.contains("/stream/")
        && input.contains("?token=");
    if is_stream_link && !input.contains("&lean=") {
        format!("{input}&lean=1").into()
    } else {
        input.into()
    }
}

/// The link by which this server's own tools read a stream through its proxy.
pub(crate) fn proxy_link(media_id: Uuid, port: u16) -> String {
    format!(
        "http://127.0.0.1:{port}/stream/{media_id}?token={}",
        stream_link_token(media_id)
    )
}

/// The token a `/stream/{id}` link carries. The route is unauthenticated (ffmpeg
/// sends no credentials), and stream ids are derived from public data, so the
/// token is what keeps anyone else from streaming through this server.
pub(crate) fn stream_link_token(media_id: Uuid) -> String {
    use hmac::Mac;
    stream_link_mac(media_id)
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `token` is [`stream_link_token`] for `media_id`, compared in
/// constant time.
pub(crate) fn is_stream_link_token(media_id: Uuid, token: &str) -> bool {
    use hmac::Mac;
    let bytes: Option<Vec<u8>> = (token.len() % 2 == 0)
        .then(|| {
            (0..token.len())
                .step_by(2)
                .map(|i| {
                    token
                        .get(i..i + 2)
                        .and_then(|h| u8::from_str_radix(h, 16).ok())
                })
                .collect()
        })
        .flatten();
    bytes.is_some_and(|b| {
        stream_link_mac(media_id)
            .verify_slice(&b)
            .is_ok()
    })
}

/// Clips AIOStreams redirects to (`/static/<clip>`) when a debrid resolve
/// fails; they are playable MP4s, so status alone reads them as alive. Mirrors
/// `StaticFiles` in AIOStreams `utils/static-errors.ts`, minus `200.mp4`.
const AIOSTREAMS_ERROR_CLIPS: &[&str] = &[
    "download_failed.mp4",
    "downloading.mp4",
    "unavailable_for_legal_reasons.mp4",
    "store_limit_exceeded.mp4",
    "content_proxy_limit_reached.mp4",
    "500.mp4",
    "429.mp4",
    "403.mp4",
    "401.mp4",
    "no_matching_file.mp4",
    "payment_required.mp4",
];

/// Whether `url` (after redirects) is one of [`AIOSTREAMS_ERROR_CLIPS`].
fn is_aiostreams_error_clip(url: &reqwest::Url) -> bool {
    url.path()
        .rsplit_once("/static/")
        .is_some_and(|(_, clip)| AIOSTREAMS_ERROR_CLIPS.contains(&clip))
}

/// Whether `url` (after redirects) is AIOStreams's `"downloading.mp4"` clip.
fn is_aiostreams_downloading_clip(url: &reqwest::Url) -> bool {
    url.path()
        .rsplit_once("/static/")
        .is_some_and(|(_, clip)| clip == "downloading.mp4")
}

/// Archive signatures (RAR, 7z, ZIP) occasionally served by debrid links in
/// place of the video file; ffmpeg cannot play them.
const ARCHIVE_MAGIC: &[&[u8]] =
    &[b"Rar!\x1a\x07", b"7z\xbc\xaf\x27\x1c", b"PK\x03\x04"];

static STREAM_PROXY_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent("remux-server/1.0")
            .connect_timeout(std::time::Duration::from_secs(10))
            .pool_max_idle_per_host(20)
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .tcp_keepalive(std::time::Duration::from_secs(60))
            .build()
            .expect("failed to build stream proxy client")
    });

pub struct HttpSource {
    pub url: String,
    pub request_headers: std::collections::HashMap<String, String>,
    pub response_headers: std::collections::HashMap<String, String>,
}

pub struct LocalSource {
    pub path: PathBuf,
}

/// Public trackers used as fallback when a torrent stream provides none.
/// Sourced from https://github.com/ngosang/trackerslist (trackers_best).
const DEFAULT_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://wepzone.net:6969/announce",
    "udp://tracker.srv00.com:6969/announce",
];

pub struct TorrentSource {
    pub info_hash: String,
    pub file_hint: Option<String>,
    pub file_idx: Option<usize>,
    pub trackers: Vec<TrackerUrl>,
}

impl TorrentSource {
    fn to_magnet(&self) -> String {
        let mut m = format!("magnet:?xt=urn:btih:{}", self.info_hash);
        let trackers = &self.trackers;
        if trackers.is_empty() {
            for t in DEFAULT_TRACKERS {
                m.push_str(&format!("&tr={}", urlencoding::encode(t)));
            }
        } else {
            for t in trackers {
                let t: &str = t.as_ref();
                m.push_str(&format!("&tr={}", urlencoding::encode(t)));
            }
        }
        if let Some(idx) = self.file_idx {
            m.push_str(&format!("&file_idx={}", idx));
        }
        if let Some(hint) = &self.file_hint {
            m.push_str(&format!("&file={}", urlencoding::encode(hint)));
        }
        m
    }
}

impl HttpSource {
    pub(crate) async fn serve_with_downloading_clip(
        &self,
        headers: &HeaderMap,
        allow_downloading_clip: bool,
    ) -> Result<Response> {
        self.serve_inner_with(headers, false, allow_downloading_clip)
            .await
    }

    async fn serve_inner(
        &self,
        headers: &HeaderMap,
        bound_finite_ranges: bool,
    ) -> Result<Response> {
        self.serve_inner_with(headers, bound_finite_ranges, false)
            .await
    }

    async fn serve_inner_with(
        &self,
        headers: &HeaderMap,
        bound_finite_ranges: bool,
        allow_downloading_clip: bool,
    ) -> Result<Response> {
        let requested_range = bound_finite_ranges
            .then(|| {
                headers
                    .get(http::header::RANGE)
                    .and_then(|value| {
                        value
                            .to_str()
                            .ok()
                    })
                    .and_then(parse_open_or_finite_range)
            })
            .flatten();
        let mut req = STREAM_PROXY_CLIENT
            .clone()
            .get(&self.url);
        if let Some((start, _)) = requested_range {
            // librqbit accepts only `bytes=N-`. Normalize finite ranges and
            // cap the proxied response body to the client's requested length.
            req = req.header(http::header::RANGE, format!("bytes={start}-"));
        } else if let Some(v) = headers.get(http::header::RANGE) {
            req = req.header(http::header::RANGE, v.clone());
        }
        for (k, v) in &self.request_headers {
            req = req.header(k.as_str(), v.as_str());
        }

        let upstream = req
            .send()
            .await
            .context_bad_request("upstream request failed")?;

        // A resolve can fail after any liveness check; AIOStreams then
        // redirects to an error clip, which is not the release. Allow
        // `downloading.mp4` only when explicitly serving an uncached stream.
        if is_aiostreams_error_clip(upstream.url())
            && !(allow_downloading_clip
                && is_aiostreams_downloading_clip(upstream.url()))
        {
            return Err(anyhow::anyhow!(
                "upstream redirected to an AIOStreams error clip"
            ))
            .context_bad_gateway("upstream redirected to an error clip");
        }

        let upstream_status = upstream.status();
        // reqwest follows redirects that carry a usable `Location`, so a 3xx
        // reaching us has none (or the hop limit ran out). Mirroring it would
        // send the client a redirect with no target, as the header whitelist
        // below drops `Location`; fail loudly instead.
        if upstream_status.is_redirection() {
            return Err(anyhow::anyhow!(
                "upstream answered {upstream_status} without a followable Location"
            ))
            .context_bad_gateway("upstream redirect has no usable target");
        }
        let upstream_headers = upstream
            .headers()
            .clone();
        let total_length = upstream_headers
            .get(http::header::CONTENT_RANGE)
            .and_then(|value| {
                value
                    .to_str()
                    .ok()
            })
            .and_then(|value| value.rsplit_once('/'))
            .and_then(|(_, total)| {
                total
                    .parse::<u64>()
                    .ok()
            });
        let bounded_range = requested_range
            .filter(|(_, end)| {
                end.is_some() && upstream_status == http::StatusCode::PARTIAL_CONTENT
            })
            .map(|(start, end)| {
                let requested_end = end.expect("filtered to finite range");
                let end = total_length
                    .map(|total| requested_end.min(total.saturating_sub(1)))
                    .unwrap_or(requested_end);
                let length = end
                    .saturating_sub(start)
                    .saturating_add(1);
                (start, end, length)
            });
        // A player that seeks a remote file the origin won't range for (iOS
        // AVPlayer against a plain file server) needs the proxy to serve the
        // range itself (#655) by skipping into the upstream body. For a large
        // file the origin's answer is mirrored instead, and the client is told
        // ranges are unavailable rather than waiting on a multi-gigabyte
        // pre-read.
        let client_range = headers
            .get(http::header::RANGE)
            .and_then(|value| {
                value
                    .to_str()
                    .ok()
            });
        let upstream_length = upstream_headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|value| {
                value
                    .to_str()
                    .ok()
            })
            .and_then(|value| {
                value
                    .parse::<u64>()
                    .ok()
            });
        // The length of a whole body, which a range can be served from.
        let whole_length = upstream_length.filter(|_| {
            requested_range.is_none() && upstream_status == http::StatusCode::OK
        });
        let self_served = client_range
            .zip(whole_length)
            .and_then(|(range, total)| self_served_range(range, total));
        // Jellyfin's rule: advertise only the range support the origin really
        // has, and none when it says nothing. A file small enough to serve its
        // ranges here has them, also in the answer to a request without one.
        let accept_ranges = if whole_length
            .is_some_and(|total| total <= SELF_SERVED_RANGE_MAX_SIZE)
            || upstream_status == http::StatusCode::PARTIAL_CONTENT
            || upstream_status == http::StatusCode::RANGE_NOT_SATISFIABLE
            || upstream_headers
                .get(http::header::ACCEPT_RANGES)
                .and_then(|value| {
                    value
                        .to_str()
                        .ok()
                })
                .is_some_and(|value| {
                    // Jellyfin mirrors the origin's value; a list that
                    // contains bytes still means the origin ranges.
                    value
                        .split(',')
                        .any(|part| {
                            part.trim()
                                .eq_ignore_ascii_case("bytes")
                        })
                }) {
            http::HeaderValue::from_static("bytes")
        } else {
            http::HeaderValue::from_static("none")
        };
        let stream = upstream
            .bytes_stream()
            .map_err(io::Error::other);
        match self_served {
            Some(SelfServedRange::Unsatisfiable { total }) => {
                return Ok(range_not_satisfiable(total));
            }
            Some(SelfServedRange::Serve { start, end, total }) => {
                let length = end - start + 1;
                let mut reader = Box::pin(StreamReader::new(stream));
                let skipped = tokio::io::copy(
                    &mut (&mut reader).take(start),
                    &mut tokio::io::sink(),
                )
                .await
                .context_bad_request("upstream read failed")?;
                if skipped != start {
                    return Err(anyhow::anyhow!(
                        "upstream ended before the requested range"
                    ))
                    .context_bad_gateway("upstream ended before the requested range");
                }
                let mut resp = Response::builder()
                    .status(http::StatusCode::PARTIAL_CONTENT)
                    .body(Body::from_stream(ReaderStream::new(reader.take(length))))
                    .unwrap();
                let out = resp.headers_mut();
                if let Some(v) = upstream_headers.get(http::header::CONTENT_TYPE) {
                    out.insert(http::header::CONTENT_TYPE, v.clone());
                } else {
                    out.insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("application/octet-stream"),
                    );
                }
                out.insert(
                    http::header::ACCEPT_RANGES,
                    http::HeaderValue::from_static("bytes"),
                );
                out.insert(
                    http::header::CONTENT_LENGTH,
                    http::HeaderValue::from_str(&length.to_string())
                        .expect("range length is a valid header"),
                );
                out.insert(
                    http::header::CONTENT_RANGE,
                    http::HeaderValue::from_str(&format!(
                        "bytes {start}-{end}/{total}"
                    ))
                    .expect("range is a valid header"),
                );
                return Ok(resp);
            }
            None => {}
        }
        let body = if let Some((_, _, length)) = bounded_range {
            Body::from_stream(ReaderStream::new(StreamReader::new(stream).take(length)))
        } else {
            Body::from_stream(stream)
        };

        let mut resp = Response::builder()
            .status(if bounded_range.is_some() {
                http::StatusCode::PARTIAL_CONTENT
            } else {
                upstream_status
            })
            .body(body)
            .unwrap();
        let out = resp.headers_mut();
        for (k, v) in &upstream_headers {
            match k.as_str() {
                "content-length" | "content-type" | "content-range"
                | "last-modified" | "retry-after" => {
                    out.insert(k, v.clone());
                }
                _ => {}
            }
        }
        if let Some((start, end, length)) = bounded_range {
            out.insert(
                http::header::CONTENT_LENGTH,
                http::HeaderValue::from_str(&length.to_string())
                    .expect("range length is a valid header"),
            );
            let total = total_length
                .map(|total| total.to_string())
                .unwrap_or_else(|| "*".to_string());
            out.insert(
                http::header::CONTENT_RANGE,
                http::HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
                    .expect("range is a valid header"),
            );
        }
        if !out.contains_key(http::header::CONTENT_TYPE) {
            out.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/octet-stream"),
            );
        }
        out.insert(http::header::ACCEPT_RANGES, accept_ranges);

        Ok(resp)
    }
}

fn parse_open_or_finite_range(range: &str) -> Option<(u64, Option<u64>)> {
    let bytes = range.strip_prefix("bytes=")?;
    let (start, end) = bytes.split_once('-')?;
    if start.is_empty() || end.contains(',') {
        return None;
    }
    let start = start
        .parse()
        .ok()?;
    let end = (!end.is_empty())
        .then(|| {
            end.parse()
                .ok()
        })
        .flatten();
    end.is_none_or(|end| end >= start)
        .then_some((start, end))
}

#[async_trait]
impl StreamSource for HttpSource {
    async fn serve(&self, _state: &AppState, headers: &HeaderMap) -> Result<Response> {
        self.serve_inner(headers, false)
            .await
    }
}

#[async_trait]
impl StreamSource for LocalSource {
    async fn serve(&self, _state: &AppState, headers: &HeaderMap) -> Result<Response> {
        let file = tokio::fs::File::open(&self.path)
            .await
            .context_not_found("file not found")?;
        let metadata = file
            .metadata()
            .await
            .context_bad_request("failed to read file metadata")?;
        let file_size = metadata.len();
        let content_type = mime_from_path(&self.path);

        let range_header = headers
            .get(http::header::RANGE)
            .and_then(|v| {
                v.to_str()
                    .ok()
            });

        match resolve_range(range_header, file_size) {
            RangeRequest::Unsatisfiable => Ok(range_not_satisfiable(file_size)),
            RangeRequest::Partial(start, end) => {
                let length = end - start + 1;

                let mut file = file;
                file.seek(std::io::SeekFrom::Start(start))
                    .await
                    .context_bad_request("seek failed")?;

                let body = Body::from_stream(ReaderStream::new(file.take(length)));

                Ok(Response::builder()
                    .status(http::StatusCode::PARTIAL_CONTENT)
                    .header(http::header::CONTENT_TYPE, content_type)
                    .header(http::header::CONTENT_LENGTH, length)
                    .header(http::header::ACCEPT_RANGES, "bytes")
                    .header(
                        http::header::CONTENT_RANGE,
                        format!("bytes {}-{}/{}", start, end, file_size),
                    )
                    .body(body)
                    .unwrap())
            }
            RangeRequest::Full => {
                let body = Body::from_stream(ReaderStream::new(file));

                Ok(Response::builder()
                    .status(http::StatusCode::OK)
                    .header(http::header::CONTENT_TYPE, content_type)
                    .header(http::header::CONTENT_LENGTH, file_size)
                    .header(http::header::ACCEPT_RANGES, "bytes")
                    .body(body)
                    .unwrap())
            }
        }
    }
}

#[async_trait]
impl StreamSource for TorrentSource {
    async fn serve(&self, state: &AppState, headers: &HeaderMap) -> Result<Response> {
        let torrent = state
            .ctx
            .torrent
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("P2P is disabled"))
            .context_bad_request("P2P is disabled")?;
        let lease = torrent
            .acquire(&self.info_hash)
            .await;
        let resolved = torrent
            .resolve_url(&self.to_magnet())
            .await
            .context_bad_request("failed to resolve torrent")?;

        let response = HttpSource {
            url: resolved,
            request_headers: Default::default(),
            response_headers: Default::default(),
        }
        .serve_inner(headers, true)
        .await?;
        let (parts, body) = response.into_parts();
        let stream = async_stream::stream! {
            let _lease = lease;
            let mut stream = body.into_data_stream();
            while let Some(chunk) = stream.next().await {
                yield chunk;
            }
        };
        Ok(Response::from_parts(parts, Body::from_stream(stream)))
    }
}

/// How a request's `Range` header applies to a body of known size.
#[derive(Debug, PartialEq, Eq)]
pub enum RangeRequest {
    /// No usable `Range`: serve the whole body. Malformed and multi-range
    /// headers land here too, which RFC 9110 allows.
    Full,
    /// Inclusive byte range to serve with a 206.
    Partial(u64, u64),
    /// Nothing of the body is in range: answer 416.
    Unsatisfiable,
}

pub fn resolve_range(range: Option<&str>, total: u64) -> RangeRequest {
    let Some(spec) = range.and_then(|r| r.strip_prefix("bytes=")) else {
        return RangeRequest::Full;
    };
    let Some((start, end)) = spec
        .split_once('-')
        .filter(|_| !spec.contains(','))
    else {
        return RangeRequest::Full;
    };
    let (start, end) = (start.trim(), end.trim());
    if start.is_empty() {
        let Ok(suffix) = end.parse::<u64>() else {
            return RangeRequest::Full;
        };
        return if suffix == 0 || total == 0 {
            RangeRequest::Unsatisfiable
        } else {
            RangeRequest::Partial(total.saturating_sub(suffix), total - 1)
        };
    }
    let Ok(start) = start.parse::<u64>() else {
        return RangeRequest::Full;
    };
    let end = if end.is_empty() {
        u64::MAX
    } else {
        match end.parse::<u64>() {
            Ok(end) if end >= start => end,
            _ => return RangeRequest::Full,
        }
    };
    if start >= total {
        return RangeRequest::Unsatisfiable;
    }
    RangeRequest::Partial(start, end.min(total - 1))
}

/// Largest file the stream proxy serves ranges of when the origin ignores them:
/// music and short videos (#655). It goes by the file and not by the offset, so
/// a player that got one range of a file gets the others too.
const SELF_SERVED_RANGE_MAX_SIZE: u64 = 256 * 1024 * 1024;

/// What the proxy does with a client range the origin ignored.
#[derive(Debug, PartialEq, Eq)]
enum SelfServedRange {
    /// Serve the range by skipping into the upstream body.
    Serve { start: u64, end: u64, total: u64 },
    /// Nothing of the body is in range: answer 416, which costs no skip.
    Unsatisfiable { total: u64 },
}

fn self_served_range(range: &str, total: u64) -> Option<SelfServedRange> {
    match resolve_range(Some(range), total) {
        RangeRequest::Partial(start, end) if total <= SELF_SERVED_RANGE_MAX_SIZE => {
            Some(SelfServedRange::Serve { start, end, total })
        }
        RangeRequest::Unsatisfiable => Some(SelfServedRange::Unsatisfiable { total }),
        // Malformed, multi-range or a large file: mirror the origin.
        _ => None,
    }
}

pub fn range_not_satisfiable(total: u64) -> Response {
    Response::builder()
        .status(http::StatusCode::RANGE_NOT_SATISFIABLE)
        .header(http::header::ACCEPT_RANGES, "bytes")
        .header(http::header::CONTENT_RANGE, format!("bytes */{total}"))
        .header(http::header::CONTENT_LENGTH, 0)
        .body(Body::empty())
        .unwrap()
}

pub fn mime_from_path(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    // Check audio-specific extensions first so that formats like .m4a (which
    // aliases to VideoContainer::Mp4 for profile matching) still get the
    // correct audio/* mime type.
    if let Some(c) = remux_sdks::remux::AudioContainer::parse_known(ext) {
        return c.mime_type();
    }
    if let Some(c) = remux_sdks::remux::VideoContainer::parse_known(ext) {
        return c.mime_type();
    }
    "application/octet-stream"
}

#[cfg(test)]
mod tests {
    use super::{
        HttpSource, RangeRequest, SELF_SERVED_RANGE_MAX_SIZE, STREAM_PROXY_CLIENT,
        SelfServedRange, StreamDescriptor, StreamInfo, TrackerUrl, is_tracker_url,
        mime_from_path, resolve_range, self_served_range,
    };
    use axum::response::Response;
    use std::path::Path;

    #[test]
    fn lean_input_marks_only_our_own_stream_links() {
        let link = "http://127.0.0.1:8096/stream/abc?token=t";
        assert_eq!(super::lean_input(link), format!("{link}&lean=1"));
        // Asked once, not twice.
        let lean = super::lean_input(link).into_owned();
        assert_eq!(super::lean_input(&lean), lean);
        // Debrid and other HTTP sources, local files and live inputs stay.
        for other in [
            "https://cdn.example.com/stream/abc?token=t",
            "/media/movie.mkv",
            "rtsp://127.0.0.1:554/stream/1",
        ] {
            assert_eq!(super::lean_input(other), other);
        }
    }

    #[test]
    fn only_a_reachable_hls_playlist_without_headers_is_passed_through() {
        let url = "https://content.uplynk.com/channel/abc.M3U8?pbs=1";
        assert_eq!(StreamDescriptor::http(url).passthrough_hls_url(), Some(url));
        for not in [
            "https://example.com/movie.mp4",
            "https://example.com/live.ts?f=.m3u8",
            "http://192.168.1.10/live.m3u8",
            "http://tvheadend:9981/live.m3u8",
        ] {
            assert_eq!(
                StreamDescriptor::http(not).passthrough_hls_url(),
                None,
                "{not}"
            );
        }
        let with_headers = StreamDescriptor::Http {
            url: url.into(),
            request_headers: [("Referer".to_string(), "https://x".to_string())].into(),
            response_headers: Default::default(),
        };
        assert_eq!(with_headers.passthrough_hls_url(), None);
        assert_eq!(
            StreamDescriptor::rtsp("rtsp://cam/live.m3u8").passthrough_hls_url(),
            None
        );
    }

    /// `notWebReady` means the addon itself says the URL is not for a client:
    /// it may need a proxy, headers or a referer. Such a stream must stay on
    /// the relay even when its host is public and it names an `.m3u8`.
    #[test]
    fn a_not_web_ready_stream_is_not_client_reachable() {
        let info = StreamInfo {
            descriptor: StreamDescriptor::http("https://cdn.example.com/movie.m3u8"),
            not_web_ready: true,
            ..Default::default()
        };
        assert_eq!(info.client_reachable_url(), None);
        assert_eq!(info.passthrough_hls_url(), None);
    }

    /// A client can't send the headers an addon asks for, so a stream that
    /// needs them stays on the relay even on a public host.
    #[test]
    fn a_stream_that_needs_request_headers_is_not_client_reachable() {
        let url = "https://cdn.example.com/movie.mp4";
        let plain = StreamInfo {
            descriptor: StreamDescriptor::http(url),
            ..Default::default()
        };
        assert_eq!(plain.client_reachable_url(), Some(url));
        let with_headers = StreamInfo {
            descriptor: StreamDescriptor::Http {
                url: url.into(),
                request_headers: [(
                    "Referer".to_string(),
                    "https://addon.example.com/".to_string(),
                )]
                .into(),
                response_headers: Default::default(),
            },
            ..Default::default()
        };
        assert_eq!(with_headers.client_reachable_url(), None);
    }

    /// A stream that asks for headers must hand them to ffprobe too; without
    /// this, probing a protected addon source fails even though playback
    /// through the relay would have worked.
    #[test]
    fn request_headers_become_ffprobe_header_lines() {
        let with_headers = StreamDescriptor::Http {
            url: "https://example.com/movie.mkv".into(),
            request_headers: [("User-Agent".to_string(), "AIOStreams/1.0".to_string())]
                .into(),
            response_headers: Default::default(),
        };
        assert_eq!(
            with_headers
                .request_headers_string()
                .as_deref(),
            Some("User-Agent: AIOStreams/1.0\r\n")
        );
        assert_eq!(
            StreamDescriptor::http("https://example.com/movie.mkv")
                .request_headers_string(),
            None
        );
    }

    /// Dispatcharr's channel URLs name no `.m3u8`, and on a tailnet their host
    /// is CGNAT, which only we can reach.
    #[test]
    fn a_source_on_a_private_or_cgnat_host_is_not_client_reachable() {
        let public = "https://tv.example.com/proxy/ts/stream/abc?output_format=hls";
        assert_eq!(
            StreamDescriptor::http(public).client_reachable_url(),
            Some(public)
        );
        assert_eq!(StreamDescriptor::http(public).passthrough_hls_url(), None);
        for internal in [
            "http://100.66.144.82:9191/proxy/ts/stream/abc?output_format=hls",
            "http://192.168.1.10:9191/proxy/ts/stream/abc",
        ] {
            assert_eq!(
                StreamDescriptor::http(internal).client_reachable_url(),
                None,
                "{internal}"
            );
        }
    }

    #[test]
    fn mime_from_path_video() {
        assert_eq!(mime_from_path(Path::new("movie.mkv")), "video/x-matroska");
        assert_eq!(mime_from_path(Path::new("movie.mp4")), "video/mp4");
        assert_eq!(mime_from_path(Path::new("movie.m4v")), "video/mp4");
        assert_eq!(mime_from_path(Path::new("movie.mov")), "video/quicktime");
        assert_eq!(mime_from_path(Path::new("movie.avi")), "video/x-msvideo");
        assert_eq!(mime_from_path(Path::new("movie.webm")), "video/webm");
        assert_eq!(mime_from_path(Path::new("movie.ts")), "video/mp2t");
        assert_eq!(mime_from_path(Path::new("movie.MKV")), "video/x-matroska");
    }

    #[test]
    fn mime_from_path_audio() {
        assert_eq!(mime_from_path(Path::new("track.mp3")), "audio/mpeg");
        assert_eq!(mime_from_path(Path::new("track.flac")), "audio/flac");
        assert_eq!(mime_from_path(Path::new("track.m4a")), "audio/mp4");
        assert_eq!(mime_from_path(Path::new("track.ogg")), "audio/ogg");
        assert_eq!(mime_from_path(Path::new("track.opus")), "audio/opus");
        assert_eq!(mime_from_path(Path::new("track.wav")), "audio/wav");
        assert_eq!(mime_from_path(Path::new("track.aac")), "audio/aac");
    }

    #[test]
    fn mime_from_path_fallback() {
        assert_eq!(
            mime_from_path(Path::new("file.m3u8")),
            "application/octet-stream"
        );
        assert_eq!(
            mime_from_path(Path::new("file.txt")),
            "application/octet-stream"
        );
        assert_eq!(
            mime_from_path(Path::new("noextension")),
            "application/octet-stream"
        );
    }

    #[test]
    fn tracker_url_validates_absolute_urls() {
        assert!(is_tracker_url("udp://tracker.opentrackr.org:1337/announce"));
        assert!(is_tracker_url("udp://opentor.net:6969"));
        assert!(is_tracker_url("https://private.example/announce"));
        assert!(is_tracker_url("http://tracker.example:8080/announce"));

        // Missing announce paths for HTTP, missing UDP ports, relative paths,
        // unsupported schemes, and non-URLs are rejected.
        assert!(!is_tracker_url("https://tracker.example"));
        assert!(!is_tracker_url("udp://tracker.example"));
        assert!(!is_tracker_url("/announce"));
        assert!(!is_tracker_url("tracker:udp://x/announce"));
        assert!(!is_tracker_url("not-a-tracker"));
        assert!(
            TrackerUrl::try_new(
                "udp://tracker.opentrackr.org:1337/announce".to_string()
            )
            .is_ok()
        );
        assert!(TrackerUrl::try_new("not-a-tracker".to_string()).is_err());
    }

    #[test]
    fn torrent_descriptor_ignores_invalid_persisted_trackers() {
        let descriptor: StreamDescriptor = serde_json::from_str(
            r#"{"Torrent":{"info_hash":"abc","file_hint":null,"file_idx":0,"trackers":["udp://opentor.net:6969","not-a-tracker"]}}"#,
        )
        .unwrap();

        let StreamDescriptor::Torrent { trackers, .. } = descriptor else {
            panic!("expected torrent descriptor");
        };
        assert_eq!(trackers.len(), 1);
        assert_eq!(trackers[0].as_ref(), "udp://opentor.net:6969");
    }

    #[test]
    fn public_json_keeps_only_a_torrents_kind_and_hash() {
        let torrent = StreamInfo {
            descriptor: StreamDescriptor::Torrent {
                info_hash: "abc".to_string(),
                file_hint: Some("Movie.mkv".to_string()),
                file_idx: Some(2),
                trackers: vec![
                    TrackerUrl::try_new("udp://t.example:1/passkey").unwrap(),
                ],
            },
            ..Default::default()
        };
        let public = torrent
            .to_public_json()
            .unwrap();
        assert_eq!(
            public["descriptor"],
            serde_json::json!({"Torrent": {
                "info_hash": "abc", "file_hint": null, "file_idx": null, "trackers": []
            }})
        );
        let round_trip: StreamInfo = serde_json::from_value(public).unwrap();
        assert!(round_trip.is_p2p() && !round_trip.is_direct());

        let http = StreamInfo {
            descriptor: StreamDescriptor::http(
                "https://user:pass@example.com/movie.mkv",
            ),
            ..Default::default()
        };
        let public = http
            .to_public_json()
            .unwrap();
        assert!(
            public
                .get("descriptor")
                .is_none()
        );
        let round_trip: StreamInfo = serde_json::from_value(public).unwrap();
        assert!(round_trip.is_direct());
    }

    #[test]
    fn a_stream_with_any_sign_of_a_service_is_not_direct() {
        let direct = StreamInfo {
            descriptor: StreamDescriptor::http("https://example.com/movie.mkv"),
            ..Default::default()
        };
        assert!(direct.is_direct());
        for service in [
            StreamInfo {
                service_id: Some("realdebrid".into()),
                ..direct.clone()
            },
            StreamInfo {
                service_cached: Some(false),
                ..direct.clone()
            },
            StreamInfo {
                seeders: Some(12),
                ..direct.clone()
            },
            StreamInfo {
                torrent_info_hash: Some("abc".into()),
                ..direct.clone()
            },
            StreamInfo {
                nzb_url: Some("https://indexer.example/getnzb?id=1".into()),
                ..direct.clone()
            },
        ] {
            assert!(!service.is_direct(), "{service:?}");
        }
        let labelled = StreamInfo {
            usenet_indexer: Some("IPTV".into()),
            ..direct
        };
        assert!(labelled.is_direct(), "a source label alone is no service");
    }

    #[test]
    fn stream_proxy_client_builds_without_panic() {
        let _ = &*STREAM_PROXY_CLIENT;
    }

    #[tokio::test]
    async fn a_host_that_never_connects_is_gone_not_slow() {
        // TEST-NET-1: never routed, so the connect fails or hits the
        // connect timeout.
        let descriptor = StreamDescriptor::http("http://192.0.2.1/release.mkv");
        assert_eq!(
            descriptor
                .availability()
                .await,
            Some(false)
        );
    }

    #[tokio::test]
    async fn is_alive_rejects_error_clips_and_archives() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/playback/failed");
            then.status(307)
                .header("Location", "/static/download_failed.mp4");
        });
        for (path, body) in [
            ("/static/download_failed.mp4", &b"\x00\x00\x00\x20ftyp"[..]),
            ("/archive.mkv", b"Rar!\x1a\x07\x01\x00"),
            ("/movie.mkv", b"\x1a\x45\xdf\xa3\x01\x00\x00\x00"),
        ] {
            server.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(path);
                then.status(206)
                    .body(body);
            });
        }

        for (path, alive) in [
            ("/playback/failed", false),
            ("/archive.mkv", false),
            ("/movie.mkv", true),
        ] {
            assert_eq!(
                StreamDescriptor::http(server.url(path))
                    .is_alive()
                    .await,
                alive,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn http_proxy_preserves_rate_limit_backoff() {
        let server = httpmock::MockServer::start();
        for retry_after in ["120", "Wed, 21 Oct 2015 07:28:00 GMT"] {
            let mut upstream = server.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/limited");
                then.status(429)
                    .header("Retry-After", retry_after)
                    .body("rate limited");
            });
            let source = HttpSource {
                url: server.url("/limited"),
                request_headers: Default::default(),
                response_headers: Default::default(),
            };
            let response = source
                .serve_inner(&http::HeaderMap::new(), false)
                .await
                .unwrap();
            assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(
                response
                    .headers()
                    .get(http::header::RETRY_AFTER),
                Some(&http::HeaderValue::from_str(retry_after).unwrap())
            );
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), b"rate limited");
            upstream.assert();
            upstream.delete();
        }
    }

    #[tokio::test]
    async fn torrent_proxy_bounds_finite_ranges() {
        let server = httpmock::MockServer::start();
        let payload = vec![b'x'; 2048];
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/file.mkv")
                .header("Range", "bytes=0-");
            then.status(206)
                .header("Content-Range", "bytes 0-2047/2048")
                .header("Accept-Ranges", "bytes")
                .body(payload);
        });

        let source = HttpSource {
            url: format!("{}/file.mkv", server.base_url()),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RANGE,
            http::HeaderValue::from_static("bytes=0-1023"),
        );

        let response = source
            .serve_inner(&headers, true)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "1024");
        assert_eq!(
            response.headers()[http::header::CONTENT_RANGE],
            "bytes 0-1023/2048"
        );
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        assert_eq!(body.len(), 1024);
    }

    #[tokio::test]
    async fn static_stream_never_mirrors_a_redirect_without_location() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/no-target");
            then.status(307);
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/hop");
            then.status(307)
                .header("Location", "/file.flac");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/file.flac");
            then.status(200)
                .body(vec![b'x'; 16]);
        });

        let serve = |path: &str| {
            let source = HttpSource {
                url: format!("{}{path}", server.base_url()),
                request_headers: Default::default(),
                response_headers: Default::default(),
            };
            async move {
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::RANGE,
                    http::HeaderValue::from_static("bytes=0-"),
                );
                source
                    .serve_inner(&headers, false)
                    .await
            }
        };

        // A 3xx with no Location must not reach the client as a 3xx.
        assert!(
            serve("/no-target")
                .await
                .is_err()
        );

        // A redirect with a Location is followed, not mirrored.
        let followed = serve("/hop")
            .await
            .unwrap();
        assert!(
            followed
                .status()
                .is_success()
        );
    }

    #[tokio::test]
    async fn static_stream_refuses_an_aiostreams_error_clip() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/playback/blocked");
            then.status(307)
                .header("Location", "/static/unavailable_for_legal_reasons.mp4");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/static/unavailable_for_legal_reasons.mp4");
            then.status(200)
                .body("error clip");
        });
        let source = HttpSource {
            url: server.url("/playback/blocked"),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };

        let blocked = source
            .serve_inner(&http::HeaderMap::new(), false)
            .await
            .err()
            .expect("the error clip must not be served");
        assert_eq!(blocked.status(), http::StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn torrent_proxy_does_not_rewrite_full_responses_as_partial() {
        let server = httpmock::MockServer::start();
        let payload = vec![b'x'; 2048];
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/file.mkv")
                .header("Range", "bytes=0-");
            then.status(200)
                .header("Accept-Ranges", "bytes")
                .body(payload);
        });

        let source = HttpSource {
            url: format!("{}/file.mkv", server.base_url()),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RANGE,
            http::HeaderValue::from_static("bytes=0-1023"),
        );

        let response = source
            .serve_inner(&headers, true)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        assert_eq!(body.len(), 2048);
    }

    #[test]
    fn resolve_range_handles_every_range_form() {
        let r = |range, total| resolve_range(Some(range), total);
        assert_eq!(r("bytes=100-199", 1000), RangeRequest::Partial(100, 199));
        assert_eq!(r("bytes=900-", 1000), RangeRequest::Partial(900, 999));
        assert_eq!(r("bytes=-50", 1000), RangeRequest::Partial(950, 999));
        assert_eq!(r("bytes=-5000", 1000), RangeRequest::Partial(0, 999));
        assert_eq!(r("bytes=0-5000", 1000), RangeRequest::Partial(0, 999));
        assert_eq!(r("bytes=1000-", 1000), RangeRequest::Unsatisfiable);
        assert_eq!(r("bytes=-0", 1000), RangeRequest::Unsatisfiable);
        assert_eq!(r("bytes=0-1", 0), RangeRequest::Unsatisfiable);
        assert_eq!(r("bytes=5-1", 1000), RangeRequest::Full);
        assert_eq!(r("bytes=0-1,5-6", 1000), RangeRequest::Full);
        assert_eq!(r("items=0-1", 1000), RangeRequest::Full);
        assert_eq!(resolve_range(None, 1000), RangeRequest::Full);
    }

    async fn serve_from_upstream_without_range_support(
        range: Option<&'static str>,
    ) -> Response {
        let server = httpmock::MockServer::start();
        let payload: Vec<u8> = (0..=255u8)
            .cycle()
            .take(1000)
            .collect();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/file.mp3");
            then.status(200)
                .header("Content-Type", "audio/mpeg")
                .body(payload);
        });
        let source = HttpSource {
            url: format!("{}/file.mp3", server.base_url()),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let mut headers = http::HeaderMap::new();
        if let Some(range) = range {
            headers.insert(http::header::RANGE, http::HeaderValue::from_static(range));
        }
        source
            .serve_inner(&headers, false)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn http_source_serves_ranges_itself_when_upstream_ignores_them() {
        // #655: iOS seeks a remote file whose origin ignores Range, so the
        // proxy skips into the body and answers a real 206.
        let response =
            serve_from_upstream_without_range_support(Some("bytes=100-199")).await;
        assert_eq!(response.status(), http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "100");
        assert_eq!(
            response.headers()[http::header::CONTENT_RANGE],
            "bytes 100-199/1000"
        );
        assert_eq!(response.headers()[http::header::ACCEPT_RANGES], "bytes");
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        assert_eq!(body.len(), 100);
        assert_eq!(body[0], 100);
        assert_eq!(body[99], 199);

        // A suffix range on a small file is the tail iOS reads (moov, music
        // tags).
        let response =
            serve_from_upstream_without_range_support(Some("bytes=-10")).await;
        assert_eq!(response.status(), http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[http::header::CONTENT_RANGE],
            "bytes 990-999/1000"
        );
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        assert_eq!(body.len(), 10);
        // The payload cycles 0..=255, so compare modulo 256.
        assert_eq!(body[0], (990 % 256) as u8);
        assert_eq!(body[9], (999 % 256) as u8);
    }

    #[test]
    fn self_served_ranges_stop_at_the_file_size() {
        assert_eq!(
            self_served_range("bytes=0-99", 1000),
            Some(SelfServedRange::Serve {
                start: 0,
                end: 99,
                total: 1000
            })
        );
        assert_eq!(
            self_served_range("bytes=-10", 1000),
            Some(SelfServedRange::Serve {
                start: 990,
                end: 999,
                total: 1000
            })
        );
        assert_eq!(
            self_served_range("bytes=5000-", 1000),
            Some(SelfServedRange::Unsatisfiable { total: 1000 })
        );
        // The size decides, not the offset: the last byte of the largest file
        // is served, the first of a larger one is not.
        let max = SELF_SERVED_RANGE_MAX_SIZE;
        assert_eq!(
            self_served_range(&format!("bytes={}-", max - 1), max),
            Some(SelfServedRange::Serve {
                start: max - 1,
                end: max - 1,
                total: max
            })
        );
        assert_eq!(self_served_range("bytes=0-99", max + 1), None);
        assert_eq!(
            self_served_range(&format!("bytes={}-", max + 1), max + 1),
            Some(SelfServedRange::Unsatisfiable { total: max + 1 })
        );
        assert_eq!(self_served_range("bytes=abc", 1000), None);
        assert_eq!(self_served_range("bytes=0-1,5-6", 1000), None);
    }

    #[tokio::test]
    async fn http_source_keeps_the_full_response_when_upstream_has_no_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener
                .accept()
                .await
                .unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket
                .read(&mut buf)
                .await;
            // No Content-Length: the body ends when the connection closes.
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n0123456789")
                .await
                .unwrap();
        });
        let source = HttpSource {
            url: format!("http://{addr}/file.mp3"),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RANGE,
            http::HeaderValue::from_static("bytes=0-"),
        );
        let response = source
            .serve_inner(&headers, false)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        assert!(
            !response
                .headers()
                .contains_key(http::header::CONTENT_RANGE)
        );
        // No length means no range can be resolved, so none is advertised.
        assert_eq!(response.headers()[http::header::ACCEPT_RANGES], "none");
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        assert_eq!(&body[..], b"0123456789");
    }

    #[tokio::test]
    async fn http_source_answers_416_for_an_unsatisfiable_range() {
        let response =
            serve_from_upstream_without_range_support(Some("bytes=5000-")).await;
        assert_eq!(response.status(), http::StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers()[http::header::CONTENT_RANGE],
            "bytes */1000"
        );
        assert_eq!(response.headers()[http::header::ACCEPT_RANGES], "bytes");
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "0");
    }

    #[tokio::test]
    async fn http_source_advertises_the_ranges_it_can_serve_itself() {
        let response = serve_from_upstream_without_range_support(None).await;
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.headers()[http::header::ACCEPT_RANGES], "bytes");
    }

    #[tokio::test]
    async fn stream_proxy_client_forwards_range_and_returns_206() {
        let server = httpmock::MockServer::start();

        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/file.mkv")
                .header("Range", "bytes=0-1023");
            then.status(206)
                .header("Content-Range", "bytes 0-1023/1048576")
                .header("Accept-Ranges", "bytes")
                .body(b"payload".to_vec());
        });

        let resp = STREAM_PROXY_CLIENT
            .clone()
            .get(format!("{}/file.mkv", server.base_url()))
            .header("Range", "bytes=0-1023")
            .send()
            .await
            .expect("request should succeed");

        assert_eq!(
            resp.status()
                .as_u16(),
            206
        );
        assert_eq!(
            resp.headers()
                .get("content-range")
                .unwrap(),
            "bytes 0-1023/1048576"
        );
        resp.text()
            .await
            .expect("body should drain");
    }

    #[tokio::test]
    async fn http_source_mirrors_an_origin_that_honors_ranges() {
        let server = httpmock::MockServer::start();

        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/file.mkv")
                .header("Range", "bytes=0-1023");
            then.status(206)
                .header("Content-Range", "bytes 0-1023/1048576")
                .header("Accept-Ranges", "bytes")
                .header("Content-Type", "video/x-matroska")
                .body(vec![7u8; 1024]);
        });

        let source = HttpSource {
            url: format!("{}/file.mkv", server.base_url()),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::RANGE,
            http::HeaderValue::from_static("bytes=0-1023"),
        );

        let response = source
            .serve_inner(&headers, false)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[http::header::CONTENT_RANGE],
            "bytes 0-1023/1048576"
        );
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "1024");
        assert_eq!(response.headers()[http::header::ACCEPT_RANGES], "bytes");
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        assert_eq!(body.len(), 1024);
        assert!(
            body.iter()
                .all(|&byte| byte == 7)
        );
    }

    #[tokio::test]
    async fn http_source_serves_a_deep_seek_into_a_small_file() {
        // A seek halfway into a FLAC, from an origin that ignores Range.
        const START: usize = 9 * 1024 * 1024;
        let payload: Vec<u8> = (0..START + 1000)
            .map(|i| (i % 251) as u8)
            .collect();
        let expected = payload[START..].to_vec();
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/song.flac");
            then.status(200)
                .header("Content-Type", "audio/flac")
                .body(payload);
        });

        let response = serve_range(
            format!("{}/song.flac", server.base_url()),
            Some(&format!("bytes={START}-")),
        )
        .await;
        assert_eq!(response.status(), http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[http::header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            response.headers()[http::header::CONTENT_RANGE],
            format!("bytes {START}-{}/{}", START + 999, START + 1000)
        );
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        assert_eq!(body, expected);
    }

    #[tokio::test]
    async fn http_source_mirrors_a_large_file_without_ranges() {
        // An origin that announces a large file and ignores Range. Its body is
        // never read, so none is sent.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let url = format!(
            "http://{}/film.mkv",
            listener
                .local_addr()
                .unwrap()
        );
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut open = Vec::new();
            while let Ok((mut socket, _)) = listener
                .accept()
                .await
            {
                let _ = socket
                    .read(&mut [0u8; 4096])
                    .await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\n\
                     Content-Length: {}\r\n\r\n",
                    SELF_SERVED_RANGE_MAX_SIZE + 1
                );
                let _ = socket
                    .write_all(head.as_bytes())
                    .await;
                open.push(socket);
            }
        });

        // The same answer for every request, also for the first bytes.
        for range in [None, Some("bytes=0-1"), Some("bytes=20000000-")] {
            let response = serve_range(url.clone(), range).await;
            assert_eq!(response.status(), http::StatusCode::OK, "{range:?}");
            assert_eq!(
                response.headers()[http::header::ACCEPT_RANGES],
                "none",
                "{range:?}"
            );
            assert!(
                !response
                    .headers()
                    .contains_key(http::header::CONTENT_RANGE),
                "{range:?}"
            );
        }
    }

    async fn serve_range(url: String, range: Option<&str>) -> Response {
        let source = HttpSource {
            url,
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let mut headers = http::HeaderMap::new();
        if let Some(range) = range {
            headers.insert(
                http::header::RANGE,
                http::HeaderValue::from_str(range).unwrap(),
            );
        }
        source
            .serve_inner(&headers, false)
            .await
            .unwrap()
    }

    #[test]
    fn is_other_file_only_when_listing_rounding_cannot_explain_the_size() {
        let indexed = StreamInfo {
            torrent_info_hash: Some("abc123".into()),
            torrent_file_idx: Some(0),
            ..Default::default()
        };
        let unindexed = StreamInfo {
            torrent_info_hash: Some("abc123".into()),
            ..Default::default()
        };
        let nzb = StreamInfo {
            nzb_url: Some("https://indexer.example/api?t=get&id=1".into()),
            ..Default::default()
        };
        let p2p = StreamInfo {
            descriptor: StreamDescriptor::Torrent {
                info_hash: "abc123".into(),
                file_hint: None,
                file_idx: None,
                trackers: vec![],
            },
            ..Default::default()
        };
        let (listed, smaller, larger) = (12_811_223_977, 8_657_935_338, 19_000_000_000);
        let cases = [
            (&indexed, listed, smaller, true),
            (&indexed, listed, larger, true),
            // 0.33% off: within three-significant-digit rounding.
            (&indexed, listed, listed - 42_000_000, false),
            // 0.53% off, but within the 0.005 GiB rounding floor.
            (&indexed, 730_144_440, 734_003_200, false),
            (&indexed, 730_144_440, 740_000_000, true),
            // May list the whole release: only a larger file contradicts it.
            (&unindexed, listed, smaller, false),
            (&unindexed, listed, larger, true),
            (&nzb, listed, smaller, false),
            (&nzb, listed, larger, true),
            (&p2p, listed, larger, false),
        ];
        for (si, listed, probed, other) in cases {
            let si = StreamInfo {
                size: Some(listed),
                ..si.clone()
            };
            assert_eq!(
                si.is_other_file(Some(probed)),
                other,
                "{listed} vs {probed}"
            );
            assert!(!si.is_other_file(None));
        }
        assert!(!indexed.is_other_file(Some(smaller)));
    }

    #[tokio::test]
    async fn static_stream_allows_downloading_clip_only_when_permitted() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/playback/uncached");
            then.status(307)
                .header("Location", "/static/downloading.mp4");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/static/downloading.mp4");
            then.status(200)
                .body("caching clip");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/playback/hard-error");
            then.status(307)
                .header("Location", "/static/500.mp4");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/static/500.mp4");
            then.status(200)
                .body("error clip");
        });

        let uncached = HttpSource {
            url: server.url("/playback/uncached"),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let blocked = uncached
            .serve_with_downloading_clip(&http::HeaderMap::new(), false)
            .await
            .err()
            .expect("cached/download path must reject downloading.mp4");
        assert_eq!(blocked.status(), http::StatusCode::BAD_GATEWAY);

        let allowed = uncached
            .serve_with_downloading_clip(&http::HeaderMap::new(), true)
            .await
            .expect("explicit uncached playback should serve downloading.mp4");
        assert_eq!(allowed.status(), http::StatusCode::OK);

        let hard_error = HttpSource {
            url: server.url("/playback/hard-error"),
            request_headers: Default::default(),
            response_headers: Default::default(),
        };
        let still_blocked = hard_error
            .serve_with_downloading_clip(&http::HeaderMap::new(), true)
            .await
            .err()
            .expect(
                "hard error clips remain blocked even when downloading.mp4 is allowed",
            );
        assert_eq!(still_blocked.status(), http::StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn resolves_to_downloading_clip_matches_redirect_and_rejects_other_clips() {
        let server = httpmock::MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/playback/evicted");
            then.status(307)
                .header("Location", "/static/downloading.mp4");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/static/downloading.mp4");
            then.status(200)
                .body("caching clip");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/playback/error");
            then.status(307)
                .header("Location", "/static/500.mp4");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/static/500.mp4");
            then.status(200)
                .body("error clip");
        });
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/movie.mp4");
            then.status(200)
                .body("real movie");
        });

        assert!(
            StreamDescriptor::http(server.url("/playback/evicted"))
                .resolves_to_downloading_clip()
                .await
        );
        assert!(
            StreamDescriptor::http(server.url("/static/downloading.mp4"))
                .resolves_to_downloading_clip()
                .await
        );
        assert!(
            !StreamDescriptor::http(server.url("/playback/error"))
                .resolves_to_downloading_clip()
                .await
        );
        assert!(
            !StreamDescriptor::http(server.url("/movie.mp4"))
                .resolves_to_downloading_clip()
                .await
        );
    }

    #[test]
    fn compute_opensubtitles_hash_requires_64kib_and_hashes_head_and_tail() {
        let dir = tempfile::tempdir().unwrap();

        let small = dir
            .path()
            .join("small.mkv");
        std::fs::write(&small, vec![1u8; 65_535]).unwrap();
        assert_eq!(super::compute_opensubtitles_hash(&small).unwrap(), None);

        let exact = dir
            .path()
            .join("exact.mkv");
        let mut data = vec![0u8; 131_072];
        data[0..8].copy_from_slice(&1u64.to_le_bytes());
        data[131_064..131_072].copy_from_slice(&2u64.to_le_bytes());
        std::fs::write(&exact, &data).unwrap();
        // Size (131072 = 0x20000) + first 8 bytes (1) + last 8 bytes (2) = 0x20003.
        assert_eq!(
            super::compute_opensubtitles_hash(&exact)
                .unwrap()
                .as_deref(),
            Some("0000000000020003")
        );
    }
}
