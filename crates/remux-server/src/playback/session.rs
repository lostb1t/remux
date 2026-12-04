use remux_sdks::remux::{AudioCodec, TranscodeReasons, VideoCodec};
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
    /// The client takes HEVC copies in MPEG-TS segments rather than fMP4.
    pub hevc_in_ts: bool,
    /// See `TranscodeParams::input_is_hls`.
    pub input_is_hls: bool,
    pub subtitle_stream_index: Option<i32>,
    pub burn_subtitle: bool,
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
            hevc_in_ts: false,
            input_is_hls: false,
            subtitle_stream_index,
            burn_subtitle,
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
        SegmentContainer::for_codecs(
            self.video_codec
                .is_copy(),
            self.source_video_codec
                .as_deref(),
            self.hevc_in_ts,
        )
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
