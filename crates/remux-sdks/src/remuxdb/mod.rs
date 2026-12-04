use crate::{
    ClientError, Endpoint, RestClient,
    remux::{MediaSourceInfo, MediaStream, MediaStreamType, VideoRangeType},
};
use http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use tracing::{debug, warn};

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct ExternalIds {
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub kitsu_id: Option<i64>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct NzbSubmission {
    pub indexer: String,
    pub indexer_guid: String,
    pub title: Option<String>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct MediaInfoPayload {
    pub client_id: Option<String>,
    pub kind: String,
    pub filename: String,
    pub torrent_info_hash: Option<String>,
    pub torrent_file_idx: Option<i32>,
    pub nzb: Option<NzbSubmission>,
    pub container: String,
    pub size: i64,
    pub duration: f64,
    pub bitrate: Option<i64>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub external_ids: Option<ExternalIds>,
    pub tracks: Vec<TrackPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TrackPayload {
    Video(VideoTrackPayload),
    Audio(AudioTrackPayload),
    Subtitle(SubtitleTrackPayload),
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct VideoTrackPayload {
    pub idx: i32,
    pub codec: String,
    pub width: i32,
    pub height: i32,
    pub fps: Option<f64>,
    pub avg_fps: Option<f64>,
    pub bit_rate: Option<i64>,
    pub bit_depth: Option<i32>,
    pub pixel_format: Option<String>,
    pub profile: Option<String>,
    pub codec_tag: Option<String>,
    pub comment: Option<String>,
    pub title: Option<String>,
    pub language: Option<String>,
    pub color_primaries: Option<String>,
    pub color_range: Option<String>,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub aspect_ratio: Option<String>,
    pub rotation: Option<i32>,
    pub is_default: Option<bool>,
    pub is_forced: Option<bool>,
    pub is_external: Option<bool>,
    pub is_hearing_impaired: Option<bool>,
    pub is_interlaced: Option<bool>,
    pub is_anamorphic: Option<bool>,
    pub hdr10_plus_present: Option<bool>,
    pub dv_profile: Option<i32>,
    pub dv_level: Option<i32>,
    pub dv_version_major: Option<i32>,
    pub dv_version_minor: Option<i32>,
    pub dv_bl_signal_compat_id: Option<i32>,
    pub dv_rpu_present: Option<bool>,
    pub dv_bl_present: Option<bool>,
    pub dv_el_present: Option<bool>,
    pub level: Option<i32>,
    pub ref_frames: Option<i32>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct AudioTrackPayload {
    pub idx: i32,
    pub codec: String,
    pub channels: i32,
    pub sample_rate: i32,
    pub bit_rate: Option<i64>,
    pub bit_depth: Option<i32>,
    pub channel_layout: Option<String>,
    pub profile: Option<String>,
    pub codec_tag: Option<String>,
    pub comment: Option<String>,
    pub title: Option<String>,
    pub language: Option<String>,
    pub is_default: Option<bool>,
    pub is_forced: Option<bool>,
    pub is_external: Option<bool>,
    pub is_hearing_impaired: Option<bool>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize)]
pub struct SubtitleTrackPayload {
    pub idx: i32,
    pub codec: Option<String>,
    pub title: Option<String>,
    pub language: Option<String>,
    pub comment: Option<String>,
    pub is_default: Option<bool>,
    pub is_forced: Option<bool>,
    pub is_external: Option<bool>,
    pub is_hearing_impaired: Option<bool>,
}

impl MediaInfoPayload {
    pub async fn submit(self, base_url: String, token: Option<String>) {
        let url = format!("{}/api/mediainfo", base_url.trim_end_matches('/'));
        let body = match serde_json::to_string(&self) {
            Ok(b) => b,
            Err(e) => {
                warn!(error = %e, "remuxdb: failed to serialize payload");
                return;
            }
        };
        debug!(url, "remuxdb: sending");
        let mut req = crate::SHARED_HTTP_CLIENT
            .post(&url)
            .header("Content-Type", "application/json")
            .body(body);
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        match req
            .send()
            .await
        {
            Ok(resp)
                if resp
                    .status()
                    .is_success() =>
            {
                debug!(url, "remuxdb: mediainfo submitted ok");
            }
            Ok(resp) => {
                let status = resp.status();
                let body = resp
                    .text()
                    .await
                    .unwrap_or_default();
                warn!(url, %status, body, "remuxdb mediainfo submission failed");
            }
            Err(e) => {
                warn!(url, error = %e, "remuxdb mediainfo submission error");
            }
        }
    }
}

/// Flat track returned by `GET /api/media/{external_id}/versions`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrackDetail {
    pub kind: String,
    pub idx: i32,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub is_forced: bool,
    #[serde(default)]
    pub is_hearing_impaired: bool,
    #[serde(default, alias = "external")]
    pub is_external: bool,
    #[serde(default)]
    pub is_anamorphic: bool,
    #[serde(default)]
    pub hdr10_plus_present: bool,
    pub codec: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub bit_rate: Option<i64>,
    pub bit_depth: Option<i32>,
    pub pixel_format: Option<String>,
    pub profile: Option<String>,
    pub level: Option<i32>,
    pub ref_frames: Option<i32>,
    // video
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub fps: Option<f64>,
    pub aspect_ratio: Option<String>,
    pub rotation: Option<i32>,
    pub color_primaries: Option<String>,
    pub color_range: Option<String>,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub dv_profile: Option<i32>,
    // audio
    pub channels: Option<i32>,
    pub sample_rate: Option<i32>,
    pub channel_layout: Option<String>,
}

/// A source (torrent or NZB) within a MediaInfo group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeSource {
    pub kind: String,
    pub filename: Option<String>,
    pub indexer: Option<String>,
    pub indexer_guid: Option<String>,
    pub torrent_info_hash: Option<String>,
    pub torrent_file_idx: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChapterDetail {
    pub id: Option<i32>,
    pub title: Option<String>,
    pub start_time: Option<f64>,
    pub end_time: Option<f64>,
}

/// One probe result returned by `GET /api/media/{external_id}/versions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaInfo {
    pub content_hash: Option<String>,
    pub container: Option<String>,
    pub duration: Option<f64>,
    pub size: Option<i64>,
    pub bitrate: Option<i64>,
    #[serde(default)]
    pub virtual_chapters: bool,
    #[serde(default)]
    pub chapters: Vec<ChapterDetail>,
    #[serde(default)]
    pub sources: Vec<ProbeSource>,
    #[serde(default)]
    pub tracks: Vec<TrackDetail>,
}

/// Popularity or trending scores returned by `GET /api/media/{imdb_id}`.
/// Values are already normalized to RemuxDB's 0–100 scale.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetricPeriods {
    #[serde(rename = "alltime")]
    pub all_time: Option<f64>,
    pub daily: Option<f64>,
    pub weekly: Option<f64>,
    pub monthly: Option<f64>,
    pub yearly: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatingSource {
    pub source: String,
    pub value: f64,
    pub votes: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaRatings {
    pub score: Option<f64>,
    pub score_average: Option<f64>,
    #[serde(default)]
    pub sources: Vec<RatingSource>,
    pub updated_at: Option<String>,
}

/// Metadata and metrics returned by `GET /api/media/{imdb_id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaMetrics {
    pub popularity: MetricPeriods,
    pub trending: MetricPeriods,
    pub ratings: Option<MediaRatings>,
}

#[derive(Clone)]
struct MediaMetricsEndpoint {
    imdb_id: String,
    client_id: String,
}

impl Endpoint for MediaMetricsEndpoint {
    type Output = MediaMetrics;

    fn path(&self) -> String {
        format!("/api/media/{}", self.imdb_id)
    }

    fn headers(&self) -> HeaderMap {
        let mut map = HeaderMap::new();
        if let Ok(value) = HeaderValue::from_str(&self.client_id) {
            map.insert("x-client-id", value);
        }
        map
    }
}

/// Result of one metrics lookup, keeping "RemuxDB has nothing for this title"
/// apart from "RemuxDB could not answer right now" so callers can retry the latter.
#[derive(Debug, Clone)]
pub enum MetricsLookup {
    Found(MediaMetrics),
    /// The title is unknown to RemuxDB (404), or RemuxDB does not understand
    /// its id (400). Retrying will not help, and the answer is about this
    /// title alone, so it is safe to remember.
    NotFound,
    /// The request failed for a reason that says nothing about the title:
    /// 401/403/422, an unparseable response or an invalid base url. A
    /// systemic problem such as a Cloudflare 403 lands here for every title,
    /// so callers must not remember it as "RemuxDB has nothing". Retrying
    /// will not help either.
    Rejected,
    /// Rate limited, 5xx (including Cloudflare's 52x) or a transport error,
    /// still failing after the client's own short retries.
    Unavailable,
}

/// Whether `error` is the kind of failure that may clear up if we wait.
fn is_transient(error: &ClientError) -> bool {
    match error {
        ClientError::Http { status, .. } => *status == 429 || *status >= 500,
        ClientError::RateLimited { .. } | ClientError::Transport(_) => true,
        _ => false,
    }
}

fn classify_metrics(result: Result<MediaMetrics, ClientError>) -> MetricsLookup {
    match result {
        Ok(metrics) => MetricsLookup::Found(metrics),
        Err(ClientError::Http { status: 404, .. }) => MetricsLookup::NotFound,
        Err(error) if is_transient(&error) => {
            debug!(%error, "remuxdb: metrics temporarily unavailable");
            MetricsLookup::Unavailable
        }
        // 400 means RemuxDB does not understand the id; same as the probe
        // path, where it is deliberately treated like a 404.
        Err(error @ ClientError::Http { status: 400, .. }) => {
            debug!(%error, "remuxdb: metrics request rejected");
            MetricsLookup::NotFound
        }
        Err(error) => {
            warn!(%error, "remuxdb: metrics fetch failed");
            MetricsLookup::Rejected
        }
    }
}

/// Fetch RemuxDB's canonical popularity, trending, and rating data for an IMDb title.
/// Unlike [`fetch_media_metrics`] this reports whether a miss is worth retrying.
pub async fn lookup_media_metrics(
    base_url: &str,
    client_id: &str,
    imdb_id: &str,
) -> MetricsLookup {
    let client = match RestClient::new(base_url.trim_end_matches('/')) {
        Ok(client) => client
            .with_retry(crate::ExponentialBackoff::builder().build_with_max_retries(3)),
        Err(error) => {
            warn!(%error, "remuxdb: invalid base url");
            return MetricsLookup::Rejected;
        }
    };
    classify_metrics(
        client
            .execute(MediaMetricsEndpoint {
                imdb_id: imdb_id.to_string(),
                client_id: client_id.to_string(),
            })
            .await,
    )
}

/// Fetch RemuxDB's canonical popularity, trending, and rating data for an IMDb title.
/// Returns `None` for a missing title or an unavailable service.
pub async fn fetch_media_metrics(
    base_url: &str,
    client_id: &str,
    imdb_id: &str,
) -> Option<MediaMetrics> {
    match lookup_media_metrics(base_url, client_id, imdb_id).await {
        MetricsLookup::Found(metrics) => Some(metrics),
        MetricsLookup::NotFound => None,
        MetricsLookup::Rejected | MetricsLookup::Unavailable => {
            warn!(%imdb_id, "remuxdb: metrics fetch failed");
            None
        }
    }
}

#[derive(Clone)]
struct MediaInfoEndpoint {
    external_id: String,
    season: Option<i32>,
    episode: Option<i32>,
    token: Option<String>,
    client_id: Option<String>,
}

impl Endpoint for MediaInfoEndpoint {
    type Output = Vec<MediaInfo>;

    fn path(&self) -> String {
        // The server reads season/episode from the id itself (`tt0903747:1:1`);
        // a bare id is a series-level lookup.
        match (self.season, self.episode) {
            (Some(s), Some(e)) => {
                format!("/api/media/{}:{s}:{e}/versions", self.external_id)
            }
            _ => format!("/api/media/{}/versions", self.external_id),
        }
    }

    fn headers(&self) -> HeaderMap {
        let mut map = HeaderMap::new();
        if let Some(t) = &self.token {
            if let Ok(v) = HeaderValue::from_str(&format!("Bearer {t}")) {
                map.insert(http::header::AUTHORIZATION, v);
            }
        }
        if let Some(id) = &self.client_id {
            if let Ok(v) = HeaderValue::from_str(id) {
                map.insert("x-client-id", v);
            }
        }
        map
    }
}

/// Fetch probe versions for a media title from RemuxDB.
/// `external_id` is the item's imdb id (e.g. `tt0113277`) or, absent that, a
/// `tmdb:{id}`-prefixed id — imdb takes priority when both are known, per
/// `db::ExternalIds::stremio_lookup_id`, which callers should use to build it.
/// For an episode pass the *series* id plus `season` and `episode`.
/// Returns `None` on 404 or any error (failures are logged at debug level).
pub async fn fetch_probe(
    base_url: &str,
    token: Option<&str>,
    client_id: Option<&str>,
    external_id: &str,
    season: Option<i32>,
    episode: Option<i32>,
) -> Option<Vec<MediaInfo>> {
    let client = match RestClient::new(base_url.trim_end_matches('/')) {
        Ok(c) => {
            c.with_retry(crate::ExponentialBackoff::builder().build_with_max_retries(3))
        }
        Err(e) => {
            warn!(error = %e, "remuxdb: invalid base url");
            return None;
        }
    };
    let ep = MediaInfoEndpoint {
        external_id: external_id.to_string(),
        season,
        episode,
        token: token.map(|s| s.to_string()),
        client_id: client_id.map(|s| s.to_string()),
    };
    match client
        .execute(ep)
        .await
    {
        Ok(versions) => {
            debug!(count = versions.len(), "remuxdb: probe versions fetched");
            Some(versions)
        }
        // 400 means RemuxDB does not understand the id (it rejects some
        // `tmdb:` ids as "invalid media_id format"); nothing to retry or warn about.
        Err(ClientError::Http {
            status: 400 | 404, ..
        }) => None,
        Err(e) => {
            warn!(error = %e, "remuxdb: probe fetch failed");
            None
        }
    }
}

impl TryFrom<&MediaStream> for TrackPayload {
    type Error = ();

    fn try_from(ms: &MediaStream) -> Result<Self, ()> {
        match ms.type_ {
            MediaStreamType::Video => Ok(TrackPayload::Video(VideoTrackPayload {
                idx: ms.index as i32,
                codec: ms
                    .codec
                    .clone()
                    .unwrap_or_default(),
                width: ms
                    .width
                    .unwrap_or(0) as i32,
                height: ms
                    .height
                    .unwrap_or(0) as i32,
                fps: ms
                    .real_frame_rate
                    .map(|f| f as f64),
                avg_fps: ms
                    .average_frame_rate
                    .map(|f| f as f64),
                bit_rate: ms.bit_rate,
                bit_depth: ms
                    .bit_depth
                    .map(|d| d as i32),
                pixel_format: ms
                    .pixel_format
                    .clone(),
                profile: ms
                    .profile
                    .clone(),
                codec_tag: ms
                    .codec_tag
                    .clone(),
                comment: ms
                    .comment
                    .clone(),
                title: ms
                    .title
                    .clone(),
                language: ms
                    .language
                    .clone(),
                color_primaries: ms
                    .color_primaries
                    .clone(),
                color_range: ms
                    .color_range
                    .clone(),
                color_space: ms
                    .color_space
                    .clone(),
                color_transfer: ms
                    .color_transfer
                    .clone(),
                aspect_ratio: ms
                    .aspect_ratio
                    .clone(),
                rotation: ms
                    .rotation
                    .map(|r| r as i32),
                is_default: Some(ms.is_default),
                is_forced: Some(ms.is_forced),
                is_external: Some(ms.is_external),
                is_hearing_impaired: Some(ms.is_hearing_impaired),
                is_interlaced: Some(ms.is_interlaced),
                is_anamorphic: ms.is_anamorphic,
                hdr10_plus_present: Some(matches!(
                    ms.video_range_type,
                    Some(
                        VideoRangeType::Hdr10Plus
                            | VideoRangeType::DoviWithHdr10Plus
                            | VideoRangeType::DoviWithElHdr10Plus
                    )
                )),
                dv_profile: ms
                    .dv_profile
                    .map(|v| v as i32),
                dv_level: ms
                    .dv_level
                    .map(|v| v as i32),
                dv_version_major: ms
                    .dv_version_major
                    .map(|v| v as i32),
                dv_version_minor: ms
                    .dv_version_minor
                    .map(|v| v as i32),
                dv_bl_signal_compat_id: ms
                    .dv_bl_signal_compatibility_id
                    .map(|v| v as i32),
                dv_rpu_present: ms
                    .rpu_present_flag
                    .map(|v| v != 0),
                dv_bl_present: ms
                    .bl_present_flag
                    .map(|v| v != 0),
                dv_el_present: ms
                    .el_present_flag
                    .map(|v| v != 0),
                level: ms
                    .level
                    .map(|v| v as i32),
                ref_frames: ms
                    .ref_frames
                    .map(|v| v as i32),
            })),
            MediaStreamType::Audio => Ok(TrackPayload::Audio(AudioTrackPayload {
                idx: ms.index as i32,
                codec: ms
                    .codec
                    .clone()
                    .unwrap_or_default(),
                channels: ms
                    .channels
                    .unwrap_or(0) as i32,
                sample_rate: ms
                    .sample_rate
                    .unwrap_or(0) as i32,
                bit_rate: ms.bit_rate,
                bit_depth: ms
                    .bit_depth
                    .map(|d| d as i32),
                channel_layout: ms
                    .channel_layout
                    .clone(),
                profile: ms
                    .profile
                    .clone(),
                codec_tag: ms
                    .codec_tag
                    .clone(),
                comment: ms
                    .comment
                    .clone(),
                title: ms
                    .title
                    .clone(),
                language: ms
                    .language
                    .clone(),
                is_default: Some(ms.is_default),
                is_forced: Some(ms.is_forced),
                is_external: Some(ms.is_external),
                is_hearing_impaired: Some(ms.is_hearing_impaired),
            })),
            MediaStreamType::Subtitle => {
                Ok(TrackPayload::Subtitle(SubtitleTrackPayload {
                    idx: ms.index as i32,
                    codec: ms
                        .codec
                        .clone(),
                    title: ms
                        .title
                        .clone(),
                    language: ms
                        .language
                        .clone(),
                    comment: ms
                        .comment
                        .clone(),
                    is_default: Some(ms.is_default),
                    is_forced: Some(ms.is_forced),
                    is_external: Some(ms.is_external),
                    is_hearing_impaired: Some(ms.is_hearing_impaired),
                }))
            }
            _ => Err(()),
        }
    }
}

impl From<&TrackDetail> for MediaStream {
    fn from(t: &TrackDetail) -> Self {
        let type_ = match t
            .kind
            .as_str()
        {
            "video" => MediaStreamType::Video,
            "audio" => MediaStreamType::Audio,
            "subtitle" => MediaStreamType::Subtitle,
            _ => MediaStreamType::Data,
        };
        // The title itself is not copied (see below); it only adds the forced
        // and hearing-impaired flags a release names there but left unset.
        let subtitle_title = t
            .title
            .as_deref()
            .filter(|_| matches!(type_, MediaStreamType::Subtitle));
        let title_forced = subtitle_title.is_some_and(MediaStream::title_marks_forced);
        let title_hearing_impaired =
            subtitle_title.is_some_and(MediaStream::title_marks_hearing_impaired);
        let mut stream = MediaStream {
            index: t.idx as i64,
            type_,
            codec: t
                .codec
                .clone(),
            bit_rate: t.bit_rate,
            bit_depth: t
                .bit_depth
                .map(|v| v as i64),
            pixel_format: t
                .pixel_format
                .clone(),
            profile: t
                .profile
                .clone(),
            // Deliberately not copying the submitter's raw track title —
            // some release groups abuse the embedded stream title tag for
            // branding (matches the policy in playback::probe's own ffprobe
            // conversion). DisplayTitle is synthesized from real attributes.
            title: None,
            language: t
                .language
                .clone(),
            is_default: t.is_default,
            is_forced: t.is_forced || title_forced,
            is_external: t.is_external,
            is_hearing_impaired: t.is_hearing_impaired || title_hearing_impaired,
            width: t
                .width
                .map(|v| v as i64),
            height: t
                .height
                .map(|v| v as i64),
            real_frame_rate: t
                .fps
                .map(|v| v as f32),
            color_primaries: t
                .color_primaries
                .clone(),
            color_range: t
                .color_range
                .clone(),
            color_space: t
                .color_space
                .clone(),
            color_transfer: t
                .color_transfer
                .clone(),
            aspect_ratio: t
                .aspect_ratio
                .clone(),
            rotation: t
                .rotation
                .map(|v| v as i64),
            dv_profile: t
                .dv_profile
                .filter(|&profile| profile > 0)
                .map(|v| v as i64),
            hdr10_plus_present_flag: Some(t.hdr10_plus_present),
            is_anamorphic: Some(t.is_anamorphic),
            level: t
                .level
                .map(|v| v as f64),
            ref_frames: t
                .ref_frames
                .map(|v| v as i64),
            channels: t
                .channels
                .map(|v| v as i64),
            sample_rate: t
                .sample_rate
                .map(|v| v as i64),
            channel_layout: t
                .channel_layout
                .clone(),
            ..Default::default()
        };
        if stream.type_ == MediaStreamType::Video {
            // RemuxDB keeps the Dolby Vision profile but not which base layer
            // it carries, which the colour transfer tells.
            stream.dv_bl_signal_compatibility_id = stream
                .dv_profile
                .map(|profile| {
                    match (
                        profile,
                        stream
                            .color_transfer
                            .as_deref(),
                    ) {
                        (7, _) => 6,
                        (5, _) => 0,
                        (_, Some("smpte2084")) => 1,
                        (_, Some("arib-std-b67")) => 4,
                        (8, _) => 2,
                        _ => 0,
                    }
                });
            let (range, range_type) = stream.video_color_range();
            stream.video_range = Some(range);
            stream.video_range_type = Some(range_type);
        }
        stream
    }
}

impl From<&MediaInfo> for MediaSourceInfo {
    fn from(version: &MediaInfo) -> Self {
        MediaSourceInfo {
            // RemuxDB is crowd-sourced — submitters aren't guaranteed to
            // canonicalize ffprobe's raw comma-joined format_name (e.g.
            // "matroska,webm") before submitting, so take the first token
            // ourselves. Without this, VideoContainer's Other(String)
            // catch-all silently accepts the raw string instead of failing,
            // and it round-trips straight back out in the API response.
            container: version
                .container
                .as_deref()
                .and_then(|s| {
                    s.split(',')
                        .next()
                })
                .map(str::trim)
                .and_then(|s| {
                    s.parse::<crate::remux::VideoContainer>()
                        .ok()
                })
                .map(|c| c.canonical()),
            size: version.size,
            run_time_ticks: version
                .duration
                .map(|d| (d * 10_000_000.0).round() as i64),
            bitrate: version.bitrate,
            media_streams: version
                .tracks
                .iter()
                .filter(|t| !t.is_external)
                .enumerate()
                .map(|(pos, t)| {
                    let mut s = MediaStream::from(t);
                    // Use sequential container position rather than mediaInfo idx.
                    // External tracks are not muxed into the container, so they
                    // are excluded above and pos here matches what FFmpeg sees.
                    s.index = pos as i64;
                    s
                })
                .collect(),
            remux: Some(crate::remux::MediaSourceRemuxInfo {
                source: Some(crate::remux::ProbeOrigin::RemuxDb),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media_info_with_container(container: &str) -> MediaInfo {
        MediaInfo {
            content_hash: None,
            container: Some(container.to_string()),
            duration: None,
            size: None,
            bitrate: None,
            virtual_chapters: false,
            chapters: vec![],
            sources: vec![],
            tracks: vec![],
        }
    }

    #[tokio::test]
    async fn submit_posts_json_with_bearer_token() {
        let server = httpmock::MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/api/mediainfo")
                .header("authorization", "Bearer secret")
                .header("content-type", "application/json")
                .json_body_partial(r#"{"filename":"a.mkv"}"#);
            then.status(200);
        });
        let payload = MediaInfoPayload {
            client_id: None,
            kind: "movie".into(),
            filename: "a.mkv".into(),
            torrent_info_hash: None,
            torrent_file_idx: None,
            nzb: None,
            container: "mkv".into(),
            size: 1,
            duration: 1.0,
            bitrate: None,
            season: None,
            episode: None,
            external_ids: None,
            tracks: vec![],
        };
        payload
            .submit(server.base_url(), Some("secret".into()))
            .await;
        mock.assert();
    }

    #[test]
    fn container_normalizes_ffprobes_raw_comma_joined_format_name() {
        // ffprobe's format.format_name for an mkv file is literally
        // "matroska,webm" — other RemuxDB submitters aren't guaranteed to
        // canonicalize it before submitting, so we must on ingestion.
        let info = media_info_with_container("matroska,webm");
        let source = MediaSourceInfo::from(&info);
        assert_eq!(source.container, Some(crate::remux::VideoContainer::Mkv));
    }

    #[test]
    fn container_trims_whitespace_around_comma_joined_tokens() {
        // Crowd-sourced submitters aren't guaranteed to format this
        // identically to ffprobe's own output — a stray space must not
        // silently drop the container (VideoContainer's FromStr does not
        // trim, so " matroska,webm" would otherwise fail to parse).
        let info = media_info_with_container(" matroska,webm");
        let source = MediaSourceInfo::from(&info);
        assert_eq!(source.container, Some(crate::remux::VideoContainer::Mkv));

        let info = media_info_with_container("matroska, webm");
        let source = MediaSourceInfo::from(&info);
        assert_eq!(source.container, Some(crate::remux::VideoContainer::Mkv));
    }

    #[test]
    fn container_normalizes_mp4_family_format_name() {
        let info = media_info_with_container("mov,mp4,m4a,3gp,3g2,mj2");
        let source = MediaSourceInfo::from(&info);
        assert_eq!(source.container, Some(crate::remux::VideoContainer::Mp4));
    }

    #[test]
    fn container_accepts_already_canonical_value() {
        let info = media_info_with_container("mkv");
        let source = MediaSourceInfo::from(&info);
        assert_eq!(source.container, Some(crate::remux::VideoContainer::Mkv));
    }

    #[test]
    fn media_info_endpoint_path_uses_versions_route() {
        let ep = MediaInfoEndpoint {
            external_id: "tt0113277".into(),
            season: None,
            episode: None,
            token: None,
            client_id: None,
        };
        assert_eq!(ep.path(), "/api/media/tt0113277/versions");
    }

    #[test]
    fn media_info_endpoint_path_carries_tmdb_prefixed_ids_with_season_episode_in_the_id()
     {
        let ep = MediaInfoEndpoint {
            external_id: "tmdb:603".into(),
            season: Some(1),
            episode: Some(2),
            token: None,
            client_id: None,
        };
        assert_eq!(ep.path(), "/api/media/tmdb:603:1:2/versions");
    }

    #[test]
    fn from_media_info_tags_probe_origin_remuxdb() {
        let info = media_info_with_container("mkv");
        let source = MediaSourceInfo::from(&info);
        assert_eq!(
            source
                .remux
                .and_then(|r| r.source),
            Some(crate::remux::ProbeOrigin::RemuxDb)
        );
    }

    #[test]
    fn track_detail_never_carries_submitters_raw_title_through() {
        // Some release groups abuse the embedded stream title tag for
        // branding (e.g. "BEN.THE.MEN"). Whatever a submitter puts in
        // TrackDetail.title must never reach our MediaStream.title.
        let track = TrackDetail {
            kind: "video".to_string(),
            title: Some("BEN.THE.MEN".to_string()),
            codec: Some("h264".to_string()),
            ..Default::default()
        };
        let stream = MediaStream::from(&track);
        assert_eq!(stream.title, None);
    }

    #[test]
    fn a_subtitle_track_titled_forced_or_sdh_gets_that_flag() {
        let subtitle = |title: &str| {
            MediaStream::from(&TrackDetail {
                kind: "subtitle".to_string(),
                title: Some(title.to_string()),
                ..Default::default()
            })
        };
        assert!(subtitle("[PGS] ENG Forced").is_forced);
        assert!(!subtitle("[PGS] ENG Forced").is_hearing_impaired);
        assert!(subtitle("[SRT] ENG SDH").is_hearing_impaired);
        assert!(!subtitle("[SRT] ENG SDH").is_forced);
        assert_eq!(subtitle("[PGS] ENG Forced").title, None);
    }

    #[test]
    fn a_dolby_vision_track_is_named_by_its_profile_and_colour_transfer() {
        let video = |profile: Option<i32>, transfer: &str| {
            MediaStream::from(&TrackDetail {
                kind: "video".to_string(),
                dv_profile: profile,
                color_transfer: Some(transfer.to_string()),
                color_space: Some("bt2020_nc".to_string()),
                color_primaries: Some("bt2020".to_string()),
                ..Default::default()
            })
        };
        let range = |stream: MediaStream| stream.video_range_type;
        assert_eq!(
            range(video(Some(8), "smpte2084")),
            Some(VideoRangeType::DoviWithHdr10)
        );
        assert_eq!(
            range(video(Some(7), "smpte2084")),
            Some(VideoRangeType::DoviWithEl)
        );
        assert_eq!(
            range(video(Some(5), "smpte2084")),
            Some(VideoRangeType::Dovi)
        );
        assert_eq!(
            range(video(Some(8), "bt709")),
            Some(VideoRangeType::DoviWithSdr)
        );
        assert_eq!(range(video(None, "smpte2084")), Some(VideoRangeType::Hdr10));
        assert_eq!(video(Some(8), "smpte2084").dv_profile, Some(8));
    }

    fn versions_endpoint(
        season: Option<i32>,
        episode: Option<i32>,
    ) -> MediaInfoEndpoint {
        MediaInfoEndpoint {
            external_id: "tt0903747".to_string(),
            season,
            episode,
            token: None,
            client_id: None,
        }
    }

    #[test]
    fn versions_path_puts_season_and_episode_in_the_id() {
        assert_eq!(
            versions_endpoint(Some(1), Some(2)).path(),
            "/api/media/tt0903747:1:2/versions"
        );
    }

    #[test]
    fn versions_path_is_a_bare_id_without_a_full_season_and_episode() {
        assert_eq!(
            versions_endpoint(None, None).path(),
            "/api/media/tt0903747/versions"
        );
        assert_eq!(
            versions_endpoint(Some(1), None).path(),
            "/api/media/tt0903747/versions"
        );
    }

    fn http_error(status: u16) -> ClientError {
        ClientError::Http {
            status,
            message: String::new(),
            endpoint: None,
            body: None,
        }
    }

    #[test]
    fn gateway_and_rate_limit_statuses_are_unavailable_not_missing() {
        for status in [429, 500, 502, 503, 504, 521, 525] {
            assert!(
                matches!(
                    classify_metrics(Err(http_error(status))),
                    MetricsLookup::Unavailable
                ),
                "status {status}"
            );
        }
    }

    #[test]
    fn not_found_maps_to_not_found() {
        assert!(matches!(
            classify_metrics(Err(http_error(404))),
            MetricsLookup::NotFound
        ));
    }

    /// 400 is how RemuxDB says it does not understand the id, which is the
    /// same as not knowing the title (the probe path treats it that way too).
    #[test]
    fn bad_request_maps_to_not_found() {
        assert!(matches!(
            classify_metrics(Err(http_error(400))),
            MetricsLookup::NotFound
        ));
    }

    #[test]
    fn blocked_and_unparseable_responses_are_rejected_not_not_found() {
        for status in [401, 403, 422] {
            assert!(
                matches!(
                    classify_metrics(Err(http_error(status))),
                    MetricsLookup::Rejected
                ),
                "status {status}"
            );
        }
        let parse = ClientError::Json {
            status: 200,
            source: serde_json::from_str::<u8>("not json").unwrap_err(),
            endpoint: None,
            body: None,
        };
        assert!(matches!(
            classify_metrics(Err(parse)),
            MetricsLookup::Rejected
        ));
        assert!(matches!(
            classify_metrics(Err(ClientError::Unauthorized)),
            MetricsLookup::Rejected
        ));
    }
}
