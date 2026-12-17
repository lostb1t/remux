use remux_sdks::remux::{
    AudioCodec, DeviceProfile, DlnaProfileType, MediaSourceInfo, TranscodeReasons,
    TranscodingProfile, TranscodingProtocol, VideoCodec, VideoContainer,
};
use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicU32},
    time::Instant,
};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub enum TranscodeState {
    Starting,
    Running,
    Complete,
    Error(String),
}

/// Container ffmpeg writes HLS segments in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentContainer {
    Ts,
    Fmp4,
}

impl SegmentContainer {
    /// iOS Safari (and the HLS spec) require fMP4 for HEVC, so copied HEVC
    /// video gets fMP4 segments; everything else uses MPEG-TS. `hevc_in_ts` is
    /// for clients that declare HEVC in TS only (webOS and Tizen play fMP4
    /// HEVC badly), see `client_wants_hevc_in_ts`.
    pub fn for_codecs(
        copy_video: bool,
        source_video_codec: Option<&str>,
        hevc_in_ts: bool,
    ) -> Self {
        let hevc_copy = copy_video
            && source_video_codec
                .and_then(|s| {
                    s.parse::<VideoCodec>()
                        .ok()
                })
                .is_some_and(|codec| codec.is_hevc());
        if hevc_copy && !hevc_in_ts {
            Self::Fmp4
        } else {
            Self::Ts
        }
    }

    /// The segment container for a recorded title, picked the way Jellyfin's
    /// StreamBuilder picks a transcoding profile: of the client's HLS video
    /// profiles, the one that can copy the source video codec, then the one
    /// that lists the source audio codec, else the first in the client's own
    /// order. Jellyfin Web lists its fMP4 profile first when the user prefers
    /// fMP4, so that preference is honoured.
    ///
    /// An HEVC copy keeps [`Self::for_codecs`]: the HLS spec requires fMP4 for
    /// HEVC, except on clients that take it in TS only. Live streams, and a
    /// client without an HLS video profile, keep it too.
    pub fn for_client(
        profile: Option<&DeviceProfile>,
        copy_video: bool,
        source_video_codec: Option<&str>,
        copy_audio: bool,
        source_audio_codec: Option<&str>,
        is_live: bool,
    ) -> Self {
        let hevc_in_ts = profile.is_some_and(client_wants_hevc_in_ts);
        let fallback = Self::for_codecs(copy_video, source_video_codec, hevc_in_ts);
        let video = source_video_codec.and_then(|s| {
            s.parse::<VideoCodec>()
                .ok()
        });
        let hevc_copy = copy_video
            && video
                .as_ref()
                .is_some_and(|c| c.is_hevc());
        let Some(profile) = profile.filter(|_| !is_live && !hevc_copy) else {
            return fallback;
        };
        let audio = source_audio_codec.and_then(|s| {
            s.parse::<AudioCodec>()
                .ok()
        });
        hls_video_profiles(profile)
            .enumerate()
            .min_by_key(|(i, p)| {
                let copies_video = copy_video
                    && video
                        .as_ref()
                        .is_some_and(|v| {
                            p.video_codec
                                .as_deref()
                                .unwrap_or_default()
                                .contains(v)
                        });
                let lists_audio = copy_audio
                    && audio
                        .as_ref()
                        .is_some_and(|a| {
                            p.audio_codec
                                .as_deref()
                                .unwrap_or_default()
                                .contains(a)
                        });
                (!copies_video, !lists_audio, *i)
            })
            .map_or(fallback, |(_, p)| match p.container {
                Some(VideoContainer::Ts) => Self::Ts,
                _ => Self::Fmp4,
            })
    }

    /// The `SegmentContainer` query value of a TranscodingUrl (`ts`, `mp4`).
    pub fn from_query(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "ts" => Some(Self::Ts),
            "mp4" | "m4s" | "fmp4" => Some(Self::Fmp4),
            _ => None,
        }
    }

    /// The `SegmentContainer` query value for this container.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Ts => "ts",
            Self::Fmp4 => "mp4",
        }
    }

    /// Whether source audio can be stream-copied into these segments.
    ///
    /// TrueHD, FLAC, and PCM have no MPEG-TS stream type. fMP4 carries FLAC,
    /// but TrueHD in MP4 is experimental in ffmpeg and browsers can't play
    /// PCM in fMP4. Unknown codecs are assumed copyable.
    pub fn can_copy_audio(self, source_audio_codec: Option<&str>) -> bool {
        match source_audio_codec.and_then(|s| {
            s.parse::<AudioCodec>()
                .ok()
        }) {
            Some(AudioCodec::TrueHd | AudioCodec::Pcm) => false,
            Some(AudioCodec::Flac) => self == Self::Fmp4,
            _ => true,
        }
    }
}

/// The client's HLS video transcoding profiles in TS or MP4, in its own order.
fn hls_video_profiles(
    profile: &DeviceProfile,
) -> impl Iterator<Item = &TranscodingProfile> {
    profile
        .transcoding_profiles
        .iter()
        .filter(|p| {
            matches!(p.type_, Some(DlnaProfileType::Video))
                && matches!(p.protocol, Some(TranscodingProtocol::Hls))
                && matches!(
                    p.container,
                    Some(
                        VideoContainer::Ts | VideoContainer::Mp4 | VideoContainer::M4v
                    )
                )
        })
}

/// Whether the client lists HEVC only for MPEG-TS HLS segments, not fMP4
/// (webOS and Tizen: their players stall on fMP4 HEVC). Every other client,
/// and one with no stored profile, keeps fMP4, which iOS and the HLS spec
/// require for HEVC.
pub(crate) fn client_wants_hevc_in_ts(profile: &DeviceProfile) -> bool {
    let lists_hevc = |ts: bool| {
        hls_video_profiles(profile)
            .filter(|p| matches!(p.container, Some(VideoContainer::Ts)) == ts)
            .any(|p| {
                p.video_codec
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|c| c.is_hevc())
            })
    };
    lists_hevc(true) && !lists_hevc(false)
}

/// Where a subtitle rendition's cues come from. Both variants are
/// resolved to bytes by the rendition segment handler and parsed
/// once per session (`SubtitleRendition::cues`); neither needs a
/// running ffmpeg, which is what makes renditions independent of
/// the A/V transcode's lifecycle (seek restarts included).
#[derive(Clone)]
pub enum SubtitleRenditionSource {
    /// An embedded track in the session's input. `stream_index` is
    /// its index in the probe, the extraction cache's key.
    Embedded { stream_index: i64 },
    /// An external track fetched through the stream layer: an
    /// add-on sidecar route resolved at session creation, or a
    /// probe-external/local sidecar descriptor.
    External(crate::stream::StreamDescriptor),
}

/// One text subtitle track offered as an HLS subtitle rendition
/// (`EXT-X-MEDIA:TYPE=SUBTITLES`) on a transcode session. Built at
/// session creation from the probe and the device's sidecar routes;
/// the list order is the rendition order in the master playlist and
/// the ordinal used in rendition URLs.
pub struct SubtitleRendition {
    /// Client-facing stream index, matching the track the client
    /// selected by index (for `DEFAULT` marking and selection updates).
    pub stream_index: i32,
    pub language: Option<String>,
    pub title: String,
    pub is_forced: bool,
    pub source: SubtitleRenditionSource,
    /// Cues parsed on first use and kept for the session's life:
    /// a track is ~10³ cues, and segment serving is then a scan and
    /// a string build with no per-segment I/O beyond the first.
    pub cues: tokio::sync::OnceCell<Arc<Vec<crate::conversions::SubtitleCue>>>,
    /// When the last cue load failed. Failures retry at most every
    /// 30s per rendition, so a dead upstream turns segment requests
    /// into one attempt per window instead of a serial retry queue
    /// (extraction and external fetches are the expensive attempts).
    pub cues_failed_at: tokio::sync::Mutex<Option<std::time::Instant>>,
    /// Serialises cue loads for this rendition: concurrent segment
    /// requests for the same track share one load attempt instead
    /// of stampeding the upstream (extraction is already
    /// single-flight downstream; external fetches are not).
    pub cues_load_lock: tokio::sync::Mutex<()>,
}

/// The rendition snapshot of a DirectPlay HLS session served through remux.
///
/// No ffmpeg runs and no [`TranscodeSession`] exists: the video variants and
/// segments stay on the upstream host, and remux serves only the rewritten
/// master playlist and the subtitle renditions. Kept in the shared store under
/// the PlaySessionId capability (`store_keys::upstream_renditions`), so the
/// rendition routes resolve it exactly like a transcode session.
pub struct UpstreamRenditionSession {
    pub item_id: Uuid,
    pub media_source_id: Uuid,
    /// The upstream media URL embedded-track extraction reads.
    pub input_url: String,
    pub renditions: Vec<Arc<SubtitleRendition>>,
    /// Stream index the master marks `DEFAULT=YES`, when the client asked
    /// for HLS delivery explicitly.
    pub default_stream_index: Option<i32>,
    /// Probe snapshot embedded renditions extract from.
    pub probe: Option<Arc<crate::api::MediaSourceInfo>>,
    pub runtime_ticks: i64,
    /// True when the source is a live channel: the rendition playlist
    /// mirrors the upstream live window instead of a static VOD timeline.
    pub is_live: bool,
    /// First variant of the upstream master, whose window the live
    /// rendition playlist mirrors (resolved at master rewrite time).
    pub variant_url: tokio::sync::Mutex<Option<url::Url>>,
    /// Request headers of the upstream source, forwarded when the live
    /// variant playlist is re-fetched.
    pub request_headers: std::collections::HashMap<String, String>,
    /// Running timeline of that variant playlist, advanced on every fetch.
    pub live_timeline: tokio::sync::Mutex<LiveTimeline>,
    /// Last variant playlist fetched, with when it was fetched: a burst of
    /// segment requests reuses it instead of re-reading it per segment.
    pub last_playlist: tokio::sync::Mutex<
        Option<(
            std::time::Instant,
            crate::playback::hls_playlist::MediaPlaylist,
        )>,
    >,
}

/// Running timeline of an upstream live playlist, kept per rendition session
/// so subtitle windows stay aligned while the playlist window slides.
///
/// The first window is anchored at `media_sequence × target duration` (the
/// stream's elapsed time is not in the playlist), and every later fetch moves
/// the anchor by the actual durations of the segments that scrolled out. So
/// differences between segments are exact, while the initial anchor carries
/// the playlist's own approximation error.
#[derive(Default)]
pub struct LiveTimeline {
    /// Absolute start (seconds) of the current window's first segment.
    window_start: f64,
    /// Media sequence the current window starts at.
    media_sequence: Option<u64>,
    /// Durations of the last playlist seen, in window order.
    durations: Vec<f64>,
    /// Windows already emitted, by media sequence (bounded history).
    windows: std::collections::HashMap<u64, (f64, f64)>,
}

impl LiveTimeline {
    /// Advance with a freshly fetched upstream playlist and return the
    /// windows of its segments as `(media sequence, start, end)`.
    pub fn update(
        &mut self,
        playlist: &crate::playback::hls_playlist::MediaPlaylist,
    ) -> Vec<(u64, f64, f64)> {
        let msn = playlist.media_sequence;
        match self.media_sequence {
            Some(previous) if msn > previous => {
                let dropped = (msn - previous) as usize;
                for index in 0..dropped {
                    self.window_start += self
                        .durations
                        .get(index)
                        .copied()
                        .unwrap_or(playlist.target_duration);
                }
            }
            Some(previous) if msn < previous => {
                // Playlist restarted or its window was reset: re-anchor.
                self.window_start = msn as f64 * playlist.target_duration;
            }
            None => self.window_start = msn as f64 * playlist.target_duration,
            _ => {}
        }
        self.media_sequence = Some(msn);
        self.durations = playlist
            .durations
            .clone();
        let starts = playlist.cumulative_starts(self.window_start);
        let mut windows = Vec::with_capacity(starts.len());
        for (index, start) in starts
            .iter()
            .enumerate()
        {
            let end = start + playlist.durations[index];
            let segment = msn + index as u64;
            self.windows
                .insert(segment, (*start, end));
            windows.push((segment, *start, end));
        }
        // Bound the history: a receiver only asks for recent segments, but
        // the window itself is retained too - keeping only a handful of
        // sequences 404s the ones that just scrolled out.
        if self
            .windows
            .len()
            > 600
        {
            let oldest = msn.saturating_sub(600);
            self.windows
                .retain(|&segment, _| segment >= oldest);
        }
        windows
    }

    pub fn window(&self, segment: u64) -> Option<(f64, f64)> {
        self.windows
            .get(&segment)
            .copied()
    }
}

pub struct TranscodeSession {
    pub id: String,
    /// The user whose request created this transcode.
    pub user_id: Uuid,
    pub item_id: Uuid,
    pub media_source_id: Uuid,
    pub output_dir: PathBuf,
    pub input_url: String,
    pub state: TranscodeState,
    /// Broadcasts state transitions so waiters can react immediately.
    pub state_tx: Arc<watch::Sender<TranscodeState>>,
    pub created_at: Instant,
    pub video_codec: crate::playback::codec::CodecTarget,
    pub audio_codec: crate::playback::codec::CodecTarget,
    pub audio_stream_index: Option<i32>,
    /// Channel count the audio is re-encoded to (None when the audio is copied).
    pub audio_channels: Option<u32>,
    /// Stream index of the audio track the session actually maps, which is the
    /// source's default when the client named none.
    pub source_audio_index: Option<i32>,
    /// The input audio track ffmpeg maps, from the probe (see
    /// `engine::InputTrack`); kept for seek restarts.
    pub audio_track: Option<crate::playback::engine::InputTrack>,
    /// The input subtitle ffmpeg burns in, from the probe.
    pub subtitle_track: Option<crate::playback::engine::InputTrack>,
    /// The same track's ordinal among the input's audio streams; the `-map`
    /// spec is built from this so streams of other types cannot shift it.
    pub source_audio_ordinal: Option<u32>,
    /// The segment container chosen from the client's profile (see
    /// `SegmentContainer::for_client`), or `None` for the HEVC rule of
    /// `SegmentContainer::for_codecs`.
    pub segment_container: Option<SegmentContainer>,
    /// See `TranscodeParams::input_is_hls`.
    pub input_is_hls: bool,
    pub subtitle_stream_index: Option<i32>,
    pub burn_subtitle: bool,
    /// Text tracks offered as HLS subtitle renditions (see
    /// `SubtitleRendition`). Empty unless renditions apply to this
    /// session (see `api::hls::subtitle_renditions_for`); burned-in
    /// and live sessions never carry any.
    pub subtitle_renditions: Vec<Arc<SubtitleRendition>>,
    /// Client index of the rendition marked `DEFAULT=YES` in the
    /// master playlist. Like Jellyfin, only set when the delivery
    /// method negotiated was `Hls`; manifest-triggered renditions
    /// are all `DEFAULT=NO` and the player picks.
    pub subtitle_rendition_default: Option<i32>,
    /// Probe snapshot embedded renditions extract from, kept only
    /// when renditions are present so their cues can be loaded
    /// lazily without re-resolving the media mid-session.
    pub subtitle_probe: Option<Arc<MediaSourceInfo>>,
    /// Whether rendition snapshot building ran for this session,
    /// even if it produced no renditions (no eligible tracks). The
    /// reuse path rebuilds a session without renditions only when
    /// this is false — otherwise a source that can never gain
    /// renditions (extraction gated off, no external routes) would
    /// be torn down and recreated on every master refetch.
    pub subtitle_renditions_attempted: bool,
    /// Probed `X-TIMESTAMP-MAP` offsets for subtitle rendition
    /// segments, keyed by (run start seconds, video segment index):
    /// the map value depends on where the current ffmpeg run's
    /// timestamps actually start, which a seek restart changes.
    /// Short critical sections only; never held across an await.
    pub subtitle_offset_cache:
        Arc<std::sync::Mutex<std::collections::HashMap<(i64, i64), i64>>>,
    /// Serialises timestamp-map probes for this session so a burst
    /// of rendition segment requests (one per track) shares one
    /// ffprobe spawn per window instead of stampeding.
    pub subtitle_probe_lock: Arc<tokio::sync::Mutex<()>>,
    /// Parsed ffmpeg playlist entries `(segment index, cumulative
    /// start ms)` keyed by the playlist file's (len, mtime): the
    /// file only grows append-only within a run, so a changed
    /// stamp is also the invalidation signal.
    pub subtitle_playlist_cache:
        Arc<std::sync::Mutex<Option<(u64, u64, Vec<(i64, i64)>)>>>,
    pub segment_length: u32,
    pub transcode_reasons: TranscodeReasons,
    /// Kill channel and done notifier for the ffmpeg subprocess.
    pub kill_tx: Option<tokio::sync::oneshot::Sender<()>>,
    pub wait_done: Arc<Notify>,
    /// Set when the session is stopped, so ffmpeg is never (re)spawned
    /// afterwards.
    pub stopped: bool,
    /// Index of the last segment the client has requested (0-based).
    pub last_segment_index: Arc<AtomicU32>,
    /// Start offset of this transcode in seconds (from start_time_ticks).
    pub start_time_secs: u32,
    /// Playback offset in seconds relative to start_time_secs, updated from progress reports.
    pub playback_offset_secs: Arc<AtomicU32>,
    /// Total runtime of the media in Jellyfin ticks (100-ns units).
    pub runtime_ticks: i64,
    /// True for live TV — variant playlist is served from the ffmpeg-written EVENT file.
    pub is_live: bool,
    /// Codec name of the source video stream (e.g. "hevc", "h264"), used when
    /// rebuilding `TranscodeParams` on seek-restart.
    pub source_video_codec: Option<String>,
    /// Codec name of the source audio stream (e.g. "eac3", "aac").
    pub source_audio_codec: Option<String>,
    /// HEVC sample-entry tag (`hvc1`/`hev1`) resolved from the client's
    /// DeviceProfile, used when stream-copying HEVC into fMP4.
    pub hevc_copy_tag: Option<String>,
    /// Profile of the source video stream (e.g. "Main 10"), used to generate
    /// the correct HLS CODECS attribute string for HEVC.
    pub source_video_profile: Option<String>,
    /// Bit depth of the source video stream, used to pick software decode
    /// when the GPU can't decode it (see `hw_accel::for_source`).
    pub source_video_bit_depth: Option<i64>,
    /// Level of the source video stream (e.g. 150.0 for level 5.0).
    pub source_video_level: Option<f64>,
    /// HDR type of the source video (SDR/HDR10/HLG/…), used for VIDEO-RANGE in master playlist.
    pub source_video_range_type: Option<remux_sdks::remux::VideoRangeType>,
    /// Source video width in pixels, used for RESOLUTION in master playlist.
    pub source_video_width: Option<i64>,
    /// Source video height in pixels, used for RESOLUTION in master playlist.
    pub source_video_height: Option<i64>,
    /// Source video frame rate (fps), used for FRAME-RATE in master playlist.
    pub source_frame_rate: Option<f32>,
    /// Target output video bitrate in bps (None for direct-copy or unknown).
    pub video_bitrate: Option<u32>,
    /// The output size limit from the client's transcoding URL (`MaxWidth` /
    /// `MaxHeight`). Kept on the session because the segment URLs of the VOD
    /// playlist carry only the play session id, and every transcode that a
    /// segment request starts (the first one, a seek, a resume) needs it.
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    /// Hardware acceleration type used for this transcode, e.g. "VAAPI", "QSV".
    pub hardware_acceleration_type: Option<String>,
}

impl TranscodeSession {
    pub fn new(
        play_session_id: String,
        user_id: Uuid,
        item_id: Uuid,
        media_source_id: Uuid,
        input_url: String,
        output_dir: PathBuf,
        video_codec: crate::playback::codec::CodecTarget,
        audio_codec: crate::playback::codec::CodecTarget,
        audio_stream_index: Option<i32>,
        subtitle_stream_index: Option<i32>,
        burn_subtitle: bool,
        segment_length: u32,
        transcode_reasons: TranscodeReasons,
        runtime_ticks: i64,
        is_live: bool,
        source_video_codec: Option<String>,
        source_audio_codec: Option<String>,
        hevc_copy_tag: Option<String>,
        source_video_profile: Option<String>,
        source_video_level: Option<f64>,
        source_video_range_type: Option<remux_sdks::remux::VideoRangeType>,
        source_video_width: Option<i64>,
        source_video_height: Option<i64>,
        source_frame_rate: Option<f32>,
        video_bitrate: Option<u32>,
        hardware_acceleration_type: Option<String>,
    ) -> Arc<tokio::sync::RwLock<Self>> {
        let _ = std::fs::create_dir_all(&output_dir);
        let (state_tx, _) = watch::channel(TranscodeState::Starting);
        Arc::new(tokio::sync::RwLock::new(Self {
            id: play_session_id,
            user_id,
            item_id,
            media_source_id,
            output_dir,
            input_url,
            state: TranscodeState::Starting,
            state_tx: Arc::new(state_tx),
            created_at: Instant::now(),
            video_codec,
            audio_codec,
            audio_stream_index,
            audio_channels: None,
            source_audio_index: None,
            audio_track: None,
            subtitle_track: None,
            source_audio_ordinal: None,
            segment_container: None,
            input_is_hls: false,
            subtitle_stream_index,
            burn_subtitle,
            subtitle_renditions: Vec::new(),
            subtitle_rendition_default: None,
            subtitle_probe: None,
            subtitle_renditions_attempted: false,
            subtitle_offset_cache: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            subtitle_probe_lock: Arc::new(tokio::sync::Mutex::new(())),
            subtitle_playlist_cache: Arc::new(std::sync::Mutex::new(None)),
            segment_length,
            transcode_reasons,
            kill_tx: None,
            wait_done: Arc::new(Notify::new()),
            stopped: false,
            last_segment_index: Arc::new(AtomicU32::new(0)),
            start_time_secs: 0,
            playback_offset_secs: Arc::new(AtomicU32::new(0)),
            runtime_ticks,
            is_live,
            source_video_codec,
            source_audio_codec,
            hevc_copy_tag,
            source_video_profile,
            source_video_bit_depth: None,
            source_video_level,
            source_video_range_type,
            source_video_width,
            source_video_height,
            source_frame_rate,
            video_bitrate,
            max_width: None,
            max_height: None,
            hardware_acceleration_type,
        }))
    }

    pub fn master_playlist_path(&self) -> PathBuf {
        self.output_dir
            .join("master.m3u8")
    }

    pub fn variant_playlist_path(&self) -> PathBuf {
        self.output_dir
            .join("main.m3u8")
    }

    pub fn segment_container(&self) -> SegmentContainer {
        self.segment_container
            .unwrap_or_else(|| {
                SegmentContainer::for_codecs(
                    self.video_codec
                        .is_copy(),
                    self.source_video_codec
                        .as_deref(),
                    false,
                )
            })
    }

    /// Returns true if this session should use fragmented MP4 (fMP4) segments
    /// rather than MPEG-TS.
    pub fn use_fmp4(&self) -> bool {
        self.segment_container() == SegmentContainer::Fmp4
    }

    pub fn segment_path(&self, segment_id: &str) -> PathBuf {
        let ext = if self.use_fmp4() { "m4s" } else { "ts" };
        self.output_dir
            .join(format!("{}.{}", segment_id, ext))
    }

    /// Path of the fMP4 initialization segment written by ffmpeg.
    pub fn init_segment_path(&self) -> PathBuf {
        self.output_dir
            .join("init.mp4")
    }

    /// Generate a Jellyfin-compatible transcoding URL
    pub fn transcoding_url(&self) -> String {
        format!(
            "/videos/{}/master.m3u8?PlaySessionId={}&VideoCodec={}&AudioCodec=aac&SegmentContainer=ts&SegmentLength={}&MediaSourceId={}",
            self.item_id
                .as_simple(),
            self.id,
            self.video_codec,
            self.segment_length,
            self.media_source_id
                .as_simple(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::SegmentContainer::{self, Fmp4, Ts};
    use remux_sdks::remux::DeviceProfile;

    /// HLS video profiles as `(container, video codecs, audio codecs)`, in
    /// the client's order.
    fn profile(hls: &[(&str, &str, &str)]) -> DeviceProfile {
        serde_json::from_value(serde_json::json!({
            "TranscodingProfiles": hls.iter().map(|(c, v, a)| serde_json::json!({
                "Type": "Video", "Protocol": "hls", "Context": "Streaming",
                "Container": c, "VideoCodec": v, "AudioCodec": a,
            })).collect::<Vec<_>>()
        }))
        .unwrap()
    }

    fn pick(
        profile: Option<&DeviceProfile>,
        copy_video: bool,
        video: &str,
        copy_audio: bool,
        audio: &str,
    ) -> SegmentContainer {
        SegmentContainer::for_client(
            profile,
            copy_video,
            Some(video),
            copy_audio,
            Some(audio),
            false,
        )
    }

    #[test]
    fn a_client_that_lists_fmp4_first_gets_fmp4() {
        // Jellyfin Web on Safari with "Prefer fMP4-HLS".
        let safari = profile(&[
            ("mp4", "av1,hevc,h264,vp9", "aac,mp3,ac3,eac3,flac,alac"),
            ("ts", "h264", "aac,mp3"),
        ]);
        assert_eq!(pick(Some(&safari), false, "h264", false, "dts"), Fmp4);
        assert_eq!(pick(Some(&safari), true, "h264", true, "aac"), Fmp4);
        // Without the setting it lists TS only.
        let ts_only = profile(&[("ts", "h264", "aac,mp3")]);
        assert_eq!(pick(Some(&ts_only), false, "h264", false, "dts"), Ts);
    }

    #[test]
    fn the_profile_that_copies_the_source_wins_then_list_order() {
        // fMP4 first, but only TS lists the copied codec.
        let p = profile(&[("mp4", "hevc", "aac"), ("ts", "h264", "aac")]);
        assert_eq!(pick(Some(&p), true, "h264", true, "aac"), Ts);
        // Both copy the video: the one listing the source audio wins.
        let p = profile(&[("ts", "h264", "aac"), ("mp4", "h264", "aac,flac")]);
        assert_eq!(pick(Some(&p), true, "h264", true, "flac"), Fmp4);
        // A full tie keeps the client's order.
        let p = profile(&[("ts", "h264", "aac"), ("mp4", "h264", "aac")]);
        assert_eq!(pick(Some(&p), true, "h264", true, "aac"), Ts);
        // AV1 copy only fits fMP4.
        let p = profile(&[("ts", "h264", "aac"), ("mp4", "av1,h264", "aac")]);
        assert_eq!(pick(Some(&p), true, "av1", true, "aac"), Fmp4);
    }

    #[test]
    fn hevc_copy_live_and_no_profile_keep_the_hevc_rule() {
        // HEVC copy: fMP4, unless the client takes HEVC in TS only.
        let ts_first = profile(&[("ts", "h264", "aac"), ("mp4", "hevc,h264", "aac")]);
        assert_eq!(pick(Some(&ts_first), true, "hevc", true, "aac"), Fmp4);
        let webos = profile(&[("ts", "h264,hevc", "aac")]);
        assert_eq!(pick(Some(&webos), true, "hevc", true, "aac"), Ts);
        // Live TV stays TS even for an fMP4-first client.
        let safari = profile(&[("mp4", "hevc,h264", "aac"), ("ts", "h264", "aac")]);
        assert_eq!(
            SegmentContainer::for_client(
                Some(&safari),
                false,
                Some("h264"),
                false,
                Some("aac"),
                true
            ),
            Ts
        );
        // No profile, or no HLS profile in it.
        assert_eq!(pick(None, false, "h264", false, "aac"), Ts);
        assert_eq!(pick(None, true, "hevc", true, "aac"), Fmp4);
        assert_eq!(
            pick(Some(&DeviceProfile::default()), false, "h264", false, "aac"),
            Ts
        );
    }

    #[test]
    fn the_url_value_round_trips() {
        for c in [Ts, Fmp4] {
            assert_eq!(SegmentContainer::from_query(c.as_query()), Some(c));
        }
        assert_eq!(SegmentContainer::from_query("MP4"), Some(Fmp4));
        assert_eq!(SegmentContainer::from_query("mkv"), None);
    }
}
