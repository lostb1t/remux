use chrono::{DateTime, Utc};
use dashmap::DashMap;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

pub use crate::playback::engine::ProgressiveProgress;
use crate::{
    common, db,
    db::auth,
    playback::{decision::PlaybackPermissions, session::TranscodeSession},
};
use remux_sdks::remux::{PlayMethod, PlaybackInfo, QueueItem};

/// Held per play session while its transcode is created: no duplicate
/// ffmpeg, and a stop arriving meanwhile waits to find it.
pub(crate) static TRANSCODE_CREATE_LOCKS: crate::keyed_lock::KeyedLock<String> =
    crate::keyed_lock::KeyedLock::new();

#[derive(Clone)]
pub struct PlaybackSession {
    pub play_session_id: String,
    pub user_id: Uuid,
    pub item_id: Uuid,
    pub media_source_id: Option<String>,
    pub device_id: String,
    pub client_name: String,
    pub position_ticks: i64,
    pub can_seek: bool,
    pub is_paused: bool,
    pub last_paused_at: Option<DateTime<Utc>>,
    pub is_muted: bool,
    pub volume_level: Option<i32>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub play_method: Option<String>,
    /// What a stream endpoint actually served, which also set `play_method`;
    /// client reports must not overwrite it.
    served: Option<ServedPlayback>,
    pub now_playing_queue: Option<Vec<QueueItem>>,
    pub playlist_item_id: Option<String>,
    pub started_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    /// Active transcode session owned by this playback session, if any.
    pub transcode: Option<Arc<tokio::sync::RwLock<TranscodeSession>>>,
    /// Stream group UUID that the selected source belongs to, if any.
    pub group_id: Option<Uuid>,
    /// Kind of the item being played, used to populate NowPlayingItem in session broadcasts.
    pub item_kind: Option<db::MediaKind>,
    /// Torrent sources selected for this playback. Their leases are released
    /// with the session, after any active HTTP response has finished reading.
    torrents: Vec<Arc<crate::torrent::TorrentLease>>,
}

impl PlaybackSession {
    /// A session on its own device playing `media_source_id` of `item_id`.
    #[cfg(test)]
    pub(crate) fn playing_for_test(
        play_session_id: &str,
        item_id: Uuid,
        media_source_id: Option<String>,
    ) -> Self {
        Self {
            play_session_id: play_session_id.to_string(),
            user_id: Uuid::nil(),
            item_id,
            media_source_id,
            device_id: play_session_id.to_string(),
            client_name: String::new(),
            position_ticks: 0,
            can_seek: true,
            is_paused: false,
            last_paused_at: None,
            is_muted: false,
            volume_level: None,
            audio_stream_index: None,
            subtitle_stream_index: None,
            play_method: None,
            served: None,
            now_playing_queue: None,
            playlist_item_id: None,
            started_at: Utc::now(),
            last_activity: Utc::now(),
            transcode: None,
            group_id: None,
            item_kind: None,
            torrents: Vec::new(),
        }
    }

    /// What a stream endpoint served for this session, if one has recorded it.
    pub fn served(&self) -> Option<&ServedPlayback> {
        self.served
            .as_ref()
    }

    /// Whether the client receives the source video without re-encoding.
    pub fn video_is_copied(&self) -> bool {
        match &self.served {
            // A stream endpoint recorded what it sent: that is the answer.
            Some(served) => served.video_copied(),
            // Nothing recorded: believe the client, unless it says it is
            // being transcoded.
            None => {
                self.play_method
                    .as_deref()
                    != Some("Transcode")
            }
        }
    }

    /// False for a transcode stub until a start or progress report names its
    /// item.
    pub(crate) fn is_reported(&self) -> bool {
        !self
            .item_id
            .is_nil()
    }
}

/// How a playback reaches the client, as the playback metrics count it:
/// unlike Jellyfin's `PlayMethod`, a remux (FFmpeg copying the video) is told
/// apart from a transcode that re-encodes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum_macros::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum MetricPlayMethod {
    DirectPlay,
    Remux,
    Transcode,
    /// No stream served yet and the client did not say.
    Unknown,
}

impl MetricPlayMethod {
    const ALL: [Self; 4] = [
        Self::DirectPlay,
        Self::Remux,
        Self::Transcode,
        Self::Unknown,
    ];

    /// What a stream endpoint served wins; otherwise the client's report.
    fn of(session: &PlaybackSession) -> Self {
        match session.served() {
            Some(ServedPlayback::Direct) => Self::DirectPlay,
            Some(ServedPlayback::Ffmpeg { video, .. }) if video.copied => Self::Remux,
            Some(ServedPlayback::Ffmpeg { .. }) => Self::Transcode,
            None => match session
                .play_method
                .as_deref()
                .and_then(|m| {
                    m.parse::<PlayMethod>()
                        .ok()
                }) {
                Some(PlayMethod::DirectPlay) => Self::DirectPlay,
                Some(PlayMethod::DirectStream) => Self::Remux,
                Some(PlayMethod::Transcode) => Self::Transcode,
                None => Self::Unknown,
            },
        }
    }
}

/// Registers `remux.playback.sessions`: reported playbacks per play method,
/// read from `sessions` only when the metrics are exported.
pub fn register_metrics(
    meter: &opentelemetry::metrics::Meter,
    sessions: PlaybackSessionManager,
) {
    meter
        .u64_observable_gauge("remux.playback.sessions")
        .with_description("Active playbacks by how they reach the client")
        .with_unit("{session}")
        .with_callback(move |observer| {
            for (method, count) in sessions.play_method_counts() {
                let method: &'static str = method.into();
                observer.observe(
                    count,
                    &[opentelemetry::KeyValue::new("play_method", method)],
                );
            }
        })
        .build();
}

/// What a stream endpoint actually served for a playback session.
#[derive(Debug, Clone)]
pub enum ServedPlayback {
    /// The source bytes, unchanged.
    Direct,
    /// FFmpeg output: how each of its tracks was produced.
    Ffmpeg {
        video: FfmpegTrack,
        audio: FfmpegTrack,
        progress: Option<Arc<ProgressiveProgress>>,
    },
}

impl PartialEq for ServedPlayback {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Direct, Self::Direct) => true,
            (
                Self::Ffmpeg {
                    video: v1,
                    audio: a1,
                    ..
                },
                Self::Ffmpeg {
                    video: v2,
                    audio: a2,
                    ..
                },
            ) => v1 == v2 && a1 == a2,
            _ => false,
        }
    }
}

impl Eq for ServedPlayback {}

impl ServedPlayback {
    /// Any FFmpeg output — remux included — is `Transcode` in Jellyfin's
    /// vocabulary; clients tell Remux / Direct Stream apart via
    /// `TranscodingInfo.IsVideoDirect` / `IsAudioDirect`.
    ///
    /// Unchanged source bytes are recorded as `DirectPlay`: remux only serves
    /// the static route when direct play is offered, so a client's
    /// `DirectStream` report is superseded by what the stream endpoint served.
    pub fn play_method(&self) -> PlayMethod {
        match self {
            Self::Direct => PlayMethod::DirectPlay,
            Self::Ffmpeg { .. } => PlayMethod::Transcode,
        }
    }

    /// Whether the client decodes the source video itself.
    pub fn video_copied(&self) -> bool {
        match self {
            Self::Direct => true,
            Self::Ffmpeg { video, .. } => video.copied,
        }
    }
}

/// One track (video or audio) of FFmpeg output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegTrack {
    /// Codec the client receives: the source's when copied, the encoder
    /// target otherwise. `None` when the source has no such track —
    /// clients read a missing video codec as audio-only output.
    pub codec: Option<String>,
    /// Stream-copied from the source rather than re-encoded.
    pub copied: bool,
}

impl FfmpegTrack {
    /// What FFmpeg does with the stream: copy it, or encode to a codec.
    pub fn new(
        output: &crate::playback::codec::CodecTarget,
        source_codec: Option<&str>,
    ) -> Self {
        match output {
            crate::playback::codec::CodecTarget::Copy => Self {
                codec: source_codec.map(str::to_string),
                copied: true,
            },
            crate::playback::codec::CodecTarget::Transcode(codec) => Self {
                codec: Some(codec.clone()),
                copied: false,
            },
        }
    }
}

/// How long an ended play session is remembered: longer than a report can be on
/// its way.
const ENDED_KEPT: chrono::Duration = chrono::Duration::minutes(1);

#[derive(Clone)]
pub struct PlaybackSessionManager {
    sessions: Arc<DashMap<String, PlaybackSession>>,
    // Requests can arrive before the client's playback-start report. Hold
    // their leases and the play method they actually served briefly, then
    // move them into the PlaybackSession on start.
    pending_torrents:
        Arc<DashMap<String, (DateTime<Utc>, Vec<Arc<crate::torrent::TorrentLease>>)>>,
    pending_play_methods: Arc<DashMap<String, (DateTime<Utc>, ServedPlayback)>>,
    // When a play session was stopped or replaced: a progress report that was
    // still on its way must not start it again.
    ended: Arc<DashMap<String, DateTime<Utc>>>,
    // Makes that handoff atomic: a request cannot be stranded in pending
    // while playback-start inserts its session. True once `stop_all` began:
    // no transcode is attached after.
    handoff: Arc<std::sync::Mutex<bool>>,
    base_dir: PathBuf,
}

impl PlaybackSessionManager {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        let base_dir = base_dir.into();
        let _ = std::fs::create_dir_all(&base_dir);
        Self {
            sessions: Arc::new(DashMap::new()),
            pending_torrents: Arc::new(DashMap::new()),
            pending_play_methods: Arc::new(DashMap::new()),
            ended: Arc::new(DashMap::new()),
            handoff: Arc::new(std::sync::Mutex::new(false)),
            base_dir,
        }
    }

    /// Handle a `POST /sessions/playing` report.
    ///
    /// Enforces the per-user session limit, resolves the optional StreamGroup
    /// source, builds and inserts the `PlaybackSession`, and emits the playback-
    /// start log line (skipped for transcode — the HLS handler logs that after
    /// it has codec/bitrate/reason details).
    pub async fn start(
        &self,
        db: &sqlx::SqlitePool,
        auth_session: &auth::AuthSession,
        data: &PlaybackInfo,
    ) -> anyhow::Result<()> {
        let play_session_id = data
            .play_session_id
            .clone()
            .unwrap_or_else(|| {
                common::get_uuid()
                    .as_simple()
                    .to_string()
            });

        // A method already recorded by a stream endpoint overrides this in
        // `insert`; until then, don't trust a method the server can't use.
        let client_play_method = constrain_client_play_method(
            db,
            &auth_session.user,
            data.play_method
                .clone(),
        )
        .await;

        // Enforce per-user concurrent-stream limit.
        let max_sessions = auth_session
            .user
            .policy
            .as_ref()
            .map(|p| p.max_active_sessions)
            .unwrap_or(0);
        if max_sessions > 0 {
            // Exclude the caller's own device: insert() will replace any existing
            // session for that device, so it doesn't consume an extra slot.
            let current = self.count_for_user(
                auth_session
                    .user
                    .id,
                Some(
                    &auth_session
                        .device
                        .id,
                ),
            );
            if current >= max_sessions as usize {
                return Err(anyhow::anyhow!("Stream limit reached")
                    .context("Maximum concurrent streams reached"));
            }
        }

        let item_id = data.item_id;
        if item_id.is_nil() {
            warn!(
                client = %auth_session.device.app_name,
                "PlaybackStart missing item_id, skipping session creation"
            );
            return Ok(());
        }

        // If the client selected a StreamGroup source, record its group UUID.
        let group_id: Option<Uuid> = if let Some(ref sid) = data.media_source_id {
            if let Ok(uid) = sid.parse::<Uuid>() {
                db::Media::get_by_id(db, &uid)
                    .await
                    .ok()
                    .flatten()
                    .filter(|m| m.kind == db::MediaKind::StreamGroup)
                    .map(|_| uid)
            } else {
                None
            }
        } else {
            None
        };

        let item = db::Media::get_by_id(db, &item_id)
            .await
            .ok()
            .flatten();
        let item_kind = item
            .as_ref()
            .map(|m| {
                m.kind
                    .clone()
            });

        // Jellyfin sets LastPlayedDate on playback start (never on a bare
        // stop) so DatePlayed-sorted lists — Continue Watching, the unified
        // Next Up feed — can rank an in-progress item by recency even before
        // it's ever been fully watched or reported any progress.
        if let Some(ref media) = item {
            if let Ok(mut state) =
                db::UserMediaState::get_or_new(db, &auth_session.user, media).await
            {
                state.last_played_at = Some(Utc::now().naive_utc());
                let _ = state
                    .save(db)
                    .await;
            }
        }

        let ps = PlaybackSession {
            play_session_id: play_session_id.clone(),
            user_id: auth_session
                .user
                .id,
            item_id,
            media_source_id: data
                .media_source_id
                .clone(),
            device_id: auth_session
                .device
                .id
                .clone(),
            client_name: auth_session
                .device
                .app_name
                .clone(),
            position_ticks: data
                .position_ticks
                .unwrap_or(0),
            can_seek: data.can_seek,
            is_paused: data.is_paused,
            last_paused_at: if data.is_paused {
                Some(Utc::now())
            } else {
                None
            },
            is_muted: data.is_muted,
            volume_level: data.volume_level,
            audio_stream_index: data.audio_stream_index,
            subtitle_stream_index: data.subtitle_stream_index,
            play_method: client_play_method
                .as_ref()
                .map(|m| m.to_string()),
            served: None,
            now_playing_queue: data
                .now_playing_queue
                .clone(),
            playlist_item_id: data
                .playlist_item_id
                .clone(),
            started_at: Utc::now(),
            last_activity: Utc::now(),
            transcode: None,
            group_id,
            item_kind,
            torrents: Vec::new(),
        };

        self.insert(ps)
            .await;

        let effective_play_method = self
            .get(&play_session_id)
            .and_then(|session| {
                session
                    .play_method
                    .and_then(|method| {
                        method
                            .parse()
                            .ok()
                    })
            });

        // For transcode sessions, master_hls_video fires the info log once it
        // has full codec/bitrate/reasons info. For direct play/stream, log here.
        let is_transcode = matches!(effective_play_method, Some(PlayMethod::Transcode));
        if !is_transcode {
            // Best-effort: fetch media title and source path for the log line.
            let media_title = db::Media::get_by_id(db, &item_id)
                .await
                .ok()
                .flatten()
                .map(|m| m.title)
                .unwrap_or_default();

            let (source_title, source_path) =
                if let Some(ref sid) = data.media_source_id {
                    if let Ok(source_uuid) = sid.parse::<Uuid>() {
                        let m = db::Media::get_by_id(db, &source_uuid)
                            .await
                            .ok()
                            .flatten();
                        (
                            m.as_ref()
                                .map(|m| {
                                    m.title
                                        .clone()
                                }),
                            m.and_then(|m| {
                                m.stream_info
                                    .map(|si| si.descriptor)
                            }),
                        )
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };

            let log_session_id = play_session_id
                .trim_start_matches("audio-")
                .trim_start_matches("video-");
            let position_secs = data
                .position_ticks
                .unwrap_or(0)
                / 10_000_000;
            info!(
                play_session_id = log_session_id,
                %item_id,
                title = %media_title,
                source = ?source_title,
                path = ?source_path,
                user = %auth_session.user.username,
                client = %auth_session.device.app_name,
                play_method = ?effective_play_method,
                audio_stream = ?data.audio_stream_index,
                subtitle_stream = ?data.subtitle_stream_index,
                position_secs,
                "▶ Playback started"
            );
        }

        Ok(())
    }

    /// Start the play session of a progress report when Remux doesn't know it:
    /// a client can switch streams without a start report, and goes on playing
    /// when Remux restarts. Jellyfin has one session per device and takes any
    /// report as what plays on it.
    pub async fn start_if_unknown(
        &self,
        db: &sqlx::SqlitePool,
        auth_session: &auth::AuthSession,
        data: &PlaybackInfo,
    ) {
        let Some(id) = &data.play_session_id else {
            return;
        };
        let just_ended = self
            .ended
            .get(id)
            .is_some_and(|at| Utc::now() - *at < ENDED_KEPT);
        if just_ended
            || data
                .item_id
                .is_nil()
            || self
                .sessions
                .contains_key(id)
        {
            return;
        }
        // Over the user's stream limit it stays unknown, as a refused start.
        if let Err(e) = self
            .start(db, auth_session, data)
            .await
        {
            debug!(play_session_id = %id, error = %e, "progress of an unknown play session ignored");
        }
    }

    /// Handle a `POST /sessions/playing/progress` report.
    ///
    /// Updates the in-memory session state, notifies the transcode buffer
    /// monitor, persists the playback position to the DB, and logs stream-
    /// selection changes. `release` is the stream being played, which the
    /// remembered track indexes are saved with.
    pub async fn progress(
        &self,
        db: &sqlx::SqlitePool,
        user: &db::User,
        psid: &str,
        data: &PlaybackInfo,
        release: Option<Uuid>,
    ) -> anyhow::Result<()> {
        let ps_snapshot = self.get(psid);
        let ps = match ps_snapshot.as_ref() {
            Some(ps) => ps,
            None => return Ok(()),
        };

        // If the session has no valid item and the progress report can't supply one,
        // it's a ghost (e.g. an unclaimed transcode stub). Evict it instead of
        // keeping it alive via last_activity.
        if ps
            .item_id
            .is_nil()
            && data
                .item_id
                .is_nil()
        {
            self.stop(psid)
                .await;
            return Ok(());
        }

        let item_id = if !data
            .item_id
            .is_nil()
        {
            data.item_id
        } else {
            ps.item_id
        };
        // A method recorded by a stream endpoint reflects what is actually
        // served; clients (jellyfin-web) re-send theirs on every report.
        let client_play_method = if ps
            .served
            .is_some()
        {
            None
        } else {
            constrain_client_play_method(
                db,
                user,
                data.play_method
                    .clone(),
            )
            .await
        };

        // Detect encode-parameter changes and log them once.
        // We ignore pause/unpause — those are not encode changes.
        let audio_changed = data
            .audio_stream_index
            .is_some()
            && data.audio_stream_index != ps.audio_stream_index;
        let subtitle_changed = data
            .subtitle_stream_index
            .is_some()
            && data.subtitle_stream_index != ps.subtitle_stream_index;
        let method_changed = client_play_method.is_some()
            && client_play_method
                .as_ref()
                .map(|m| m.to_string())
                != ps.play_method;
        if audio_changed || subtitle_changed || method_changed {
            info!(
                play_session_id = psid.trim_start_matches("audio-").trim_start_matches("video-"),
                item_id = %item_id,
                user = %user.username,
                audio_stream = if audio_changed {
                    format!("{:?} → {:?}", ps.audio_stream_index, data.audio_stream_index)
                } else {
                    format!("{:?}", ps.audio_stream_index)
                },
                subtitle_stream = if subtitle_changed {
                    format!("{:?} → {:?}", ps.subtitle_stream_index, data.subtitle_stream_index)
                } else {
                    format!("{:?}", ps.subtitle_stream_index)
                },
                play_method = if method_changed {
                    format!("{:?} → {:?}", ps.play_method, client_play_method)
                } else {
                    format!("{:?}", ps.play_method)
                },
                "⟳ Playback params changed"
            );
        }

        self.update(psid, |ps| {
            // A stream switch's new PlaySessionId is reported with progress
            // only: the stub becomes the reporting user's.
            if ps
                .user_id
                .is_nil()
            {
                ps.user_id = user.id;
            }
            if !data
                .item_id
                .is_nil()
            {
                ps.item_id = data.item_id;
            }
            if ps
                .media_source_id
                .is_none()
            {
                ps.media_source_id = data
                    .media_source_id
                    .clone();
            }
            ps.position_ticks = data
                .position_ticks
                .unwrap_or(ps.position_ticks);
            if data.is_paused && !ps.is_paused {
                ps.last_paused_at = Some(Utc::now());
            } else if !data.is_paused {
                ps.last_paused_at = None;
            }
            ps.is_paused = data.is_paused;
            ps.is_muted = data.is_muted;
            ps.volume_level = data
                .volume_level
                .or(ps.volume_level);
            ps.audio_stream_index = data
                .audio_stream_index
                .or(ps.audio_stream_index);
            ps.subtitle_stream_index = data
                .subtitle_stream_index
                .or(ps.subtitle_stream_index);
            // Re-check under the update: a stream endpoint may have recorded
            // a method since the snapshot.
            if let Some(ref method) = client_play_method {
                if ps
                    .served
                    .is_none()
                {
                    ps.play_method = Some(method.to_string());
                }
            }
            ps.last_activity = Utc::now();
        });

        if !ps.is_reported() {
            self.replace_switched(&ps.device_id, psid)
                .await;
        }

        // Update transcode buffer monitor with actual playback position.
        if let Some(position_ticks) = data.position_ticks {
            if let Some(ref ts_lock) = ps.transcode {
                if let Ok(ts) = ts_lock.try_read() {
                    let position_secs = (position_ticks / 10_000_000) as u32;
                    let offset = position_secs.saturating_sub(ts.start_time_secs);
                    ts.playback_offset_secs
                        .store(offset, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }

        // Persist the position. Like Jellyfin, a progress report past the
        // played threshold marks the item played.
        let position_ticks = data
            .position_ticks
            .unwrap_or(ps.position_ticks);
        if let Ok(Some(media)) = db::Media::get_by_id(db, &item_id).await {
            let cfg = user
                .configuration
                .as_ref()
                .map(|c| {
                    c.0.clone()
                })
                .unwrap_or_default();

            let audio_idx = if cfg.remember_audio_selections {
                data.audio_stream_index
                    .or(ps.audio_stream_index)
                    .map(|x| x as i64)
            } else {
                None
            };
            let subtitle_idx = if cfg.remember_subtitle_selections {
                data.subtitle_stream_index
                    .or(ps.subtitle_stream_index)
                    .map(|x| x as i64)
            } else {
                None
            };
            db::UserMediaState::update_playback(
                db,
                user,
                &media,
                position_ticks,
                audio_idx,
                subtitle_idx,
                release,
                Self::played_length_seconds(db, &media, release).await,
                None,
            )
            .await?;
        }

        Ok(())
    }

    /// The length a position is judged against: the probed length of the
    /// release that played, when Remux has probed it, else the item's
    /// metadata runtime. A release can be a different cut than the one the
    /// metadata describes.
    pub async fn played_length_seconds(
        db: &sqlx::SqlitePool,
        media: &db::Media,
        release: Option<uuid::Uuid>,
    ) -> Option<i64> {
        let probed = |m: &db::Media| {
            m.probe_data
                .as_ref()
                .filter(|p| !p.is_filename_guess())
                .and_then(|p| p.run_time_ticks)
                .map(|ticks| ticks / 10_000_000)
                .filter(|secs| *secs > 0)
        };
        let release_length = match release.filter(|id| *id != media.id) {
            Some(id) => db::Media::get_by_id(db, &id)
                .await
                .ok()
                .flatten()
                .and_then(|r| probed(&r)),
            None => None,
        };
        release_length
            .or_else(|| probed(media))
            .or(media.runtime)
    }

    /// Handle a `POST /sessions/playing/stopped` report.
    ///
    /// Removes the playback session (stopping any active transcode), persists
    /// the final position to the DB (with the 90 % / outro watched-mark check),
    /// and emits an info log line.
    ///
    /// Returns whether this stop crossed the watched threshold.
    pub async fn stopped(
        &self,
        ctx: &crate::AppContext,
        user: &db::User,
        psid: &str,
        data: &PlaybackInfo,
        release: Option<uuid::Uuid>,
    ) -> anyhow::Result<bool> {
        // Wait out a transcode being created for this session, so the stop
        // finds it.
        let create = TRANSCODE_CREATE_LOCKS
            .lock_if_exists(&psid.to_string())
            .await;
        let ps = self
            .stop(psid)
            .await;
        self.ended
            .insert(psid.to_string(), Utc::now());
        drop(create);

        let item_id = Some(data.item_id)
            .filter(|id| !id.is_nil())
            .or_else(|| {
                ps.as_ref()
                    .map(|s| s.item_id)
            });
        let final_ticks = data
            .position_ticks
            .or_else(|| {
                ps.as_ref()
                    .map(|s| s.position_ticks)
            });

        let played =
            Self::persist_stop(ctx, user, item_id, final_ticks, release).await?;

        let position_source = if data
            .position_ticks
            .is_some()
        {
            "report"
        } else if ps.is_some() {
            "session"
        } else {
            "missing"
        };
        info!(
            play_session_id = psid,
            position_source,
            position_ticks = ?final_ticks,
            position_available = final_ticks.is_some(),
            "Playback stopped"
        );
        Ok(played)
    }

    /// Persist the final position of a stop report (with the 90 % / outro
    /// watched-mark check) for `item_id`, if it names a known media row. A stop
    /// without an authoritative position is a no-op so it cannot overwrite a
    /// saved position with zero.
    ///
    /// Shared by session-backed stops and stop reports that arrive without any
    /// play session: some clients never call
    /// `/sessions/playing` or `/sessions/playing/progress` and their only
    /// report is the stop, carrying the item id and position but no
    /// `PlaySessionId`. Jellyfin persists that report regardless of session
    /// state, so dropping it would lose Continue Watching for those clients.
    ///
    /// Returns whether this stop crossed the watched threshold.
    pub async fn persist_stop(
        ctx: &crate::AppContext,
        user: &db::User,
        item_id: Option<uuid::Uuid>,
        final_ticks: Option<i64>,
        release: Option<uuid::Uuid>,
    ) -> anyhow::Result<bool> {
        let Some(item_id) = item_id else {
            return Ok(false);
        };
        let Some(final_ticks) = final_ticks else {
            return Ok(false);
        };
        let Ok(Some(mut media)) = db::Media::get_by_id(&ctx.db, &item_id).await else {
            return Ok(false);
        };
        let runtime = Self::played_length_seconds(&ctx.db, &media, release).await;
        let outro_start_ticks =
            Self::played_outro_start_ticks(ctx, &mut media, release).await;
        db::UserMediaState::update_playback(
            &ctx.db,
            user,
            &media,
            final_ticks,
            None, // don't overwrite stream selections on stop
            None,
            None,
            runtime,
            outro_start_ticks,
        )
        .await
    }

    /// Start ticks of the played release's outro segment, if known.
    ///
    /// Uses `AddonService::fetch_segments_for` (matching `/MediaSegments`) with
    /// a short timeout so a slow external segment addon cannot stall playback
    /// stop. Requires a known played release so another cut's chapters are
    /// never merged in.
    async fn played_outro_start_ticks(
        ctx: &crate::AppContext,
        media: &mut db::Media,
        release: Option<Uuid>,
    ) -> Option<i64> {
        if !matches!(media.kind, db::MediaKind::Episode | db::MediaKind::Movie) {
            return None;
        }
        let release = release.filter(|id| *id != media.id)?;
        if media.kind == db::MediaKind::Episode {
            let _ = media
                .grandparent(&ctx.db)
                .await;
        }
        let server_config = db::Settings::get_config_or_default(&ctx.db).await;
        let timeout = server_config
            .addon_fetch_timeout()
            .min(Duration::from_secs(2));
        match tokio::time::timeout(
            timeout,
            ctx.addons
                .fetch_segments_for(media, Some(release), ctx, true),
        )
        .await
        {
            Ok(segs) => segs
                .outro
                .map(|o| o.start_ticks)
                .filter(|t| *t > 0),
            Err(_) => {
                warn!(
                    item_id = %media.id,
                    "timed out fetching segments on playback stop; falling back to percentage threshold"
                );
                None
            }
        }
    }

    /// Read the last persisted playback position for an item. This is used
    /// when a stop arrives after the in-memory session has been evicted and
    /// the client omitted its final position.
    pub async fn persisted_position_ticks(
        db: &sqlx::SqlitePool,
        user: &db::User,
        item_id: uuid::Uuid,
    ) -> Option<i64> {
        let media = db::Media::get_by_id(db, &item_id)
            .await
            .ok()??;
        let state = db::UserMediaState::get_or_new(db, user, &media)
            .await
            .ok()?;
        Some(
            state
                .playback_position
                .saturating_mul(10_000_000),
        )
    }

    /// Insert (or replace) a playback session, preserving any transcode that was
    /// pre-attached before `report_playback_start` fired.
    /// Removes stale sessions for the same device so `get_sessions` always
    /// finds the most recent playback.
    pub async fn insert(&self, mut session: PlaybackSession) {
        // A play session belongs to the user who started it: a report from
        // another user with its id must not take it over. A transcode stub
        // (no user yet) is still taken by the start report that follows it.
        if let Some(owner) = self
            .sessions
            .get(&session.play_session_id)
            .map(|e| {
                e.value()
                    .user_id
            })
            && !owner.is_nil()
            && owner != session.user_id
        {
            warn!(
                play_session_id = %session.play_session_id,
                "ignoring a playback report for another user's play session"
            );
            return;
        }
        // Remove any previous session for this device (different play_session_id).
        // Unreported transcode stubs are left alone: a start report without
        // (or with another) PlaySessionId must not kill the stream it reports.
        self.stop_others_of_device(&session.device_id, &session.play_session_id)
            .await;
        self.ended
            .remove(&session.play_session_id);
        let _handoff = self
            .handoff
            .lock()
            .expect("handoff lock is not poisoned");
        if let Some((_, (_, pending))) = self
            .pending_torrents
            .remove(&session.play_session_id)
        {
            retain_leases(&mut session.torrents, pending);
        }
        if let Some(existing) = self
            .sessions
            .get(&session.play_session_id)
        {
            // Keep a transcode master.m3u8 attached before this report.
            if session
                .transcode
                .is_none()
            {
                session.transcode = existing
                    .transcode
                    .clone();
            }
            if session
                .served
                .is_none()
            {
                session.served = existing
                    .served
                    .clone();
                if session
                    .served
                    .is_some()
                {
                    session.play_method = existing
                        .play_method
                        .clone();
                }
            }
            retain_leases(
                &mut session.torrents,
                existing
                    .torrents
                    .clone(),
            );
        }
        if let Some((_, (_, served))) = self
            .pending_play_methods
            .remove(&session.play_session_id)
        {
            session.play_method = Some(
                served
                    .play_method()
                    .to_string(),
            );
            session.served = Some(served);
        }
        self.sessions
            .insert(
                session
                    .play_session_id
                    .clone(),
                session,
            );
    }

    /// A stream switch's new session `id` takes over from the one it replaces,
    /// whose stop the client never reports: that one would count as a second
    /// playback until it is reaped as idle.
    async fn replace_switched(&self, device_id: &str, id: &str) {
        {
            // Only a start report hands these over otherwise.
            let _handoff = self
                .handoff
                .lock()
                .expect("handoff lock is not poisoned");
            if let Some((_, (_, pending))) = self
                .pending_torrents
                .remove(id)
            {
                self.update(id, |s| retain_leases(&mut s.torrents, pending));
            }
        }
        self.stop_others_of_device(device_id, id)
            .await;
    }

    /// Ends the device's reported sessions other than `keep`: a device plays one
    /// thing at a time.
    async fn stop_others_of_device(&self, device_id: &str, keep: &str) {
        if device_id.is_empty() {
            return;
        }
        let stale: Vec<String> = self
            .sessions
            .iter()
            .filter(|e| e.device_id == device_id && e.is_reported() && e.key() != keep)
            .map(|e| {
                e.key()
                    .clone()
            })
            .collect();
        for id in stale {
            self.stop(&id)
                .await;
            self.ended
                .insert(id, Utc::now());
        }
    }

    /// Return a clone of the session, if it exists.
    pub fn get(&self, id: &str) -> Option<PlaybackSession> {
        self.sessions
            .get(id)
            .map(|e| {
                e.value()
                    .clone()
            })
    }

    /// Return a clone of the transcode session attached to this playback session.
    pub fn get_transcode(
        &self,
        id: &str,
    ) -> Option<Arc<tokio::sync::RwLock<TranscodeSession>>> {
        self.sessions
            .get(id)?
            .value()
            .transcode
            .clone()
    }

    /// Return clones of all active sessions.
    pub fn get_all(&self) -> Vec<PlaybackSession> {
        self.sessions
            .iter()
            .map(|e| {
                e.value()
                    .clone()
            })
            .collect()
    }

    /// Return the most recently active reported session for a device.
    /// Used as a fallback when the client omits PlaySessionId (e.g. DirectPlay).
    pub fn get_by_device(&self, device_id: &str) -> Option<PlaybackSession> {
        self.sessions
            .iter()
            .filter(|e| {
                e.value()
                    .device_id
                    == device_id
                    && e.value()
                        .is_reported()
            })
            .max_by_key(|e| {
                e.value()
                    .last_activity
            })
            .map(|e| {
                e.value()
                    .clone()
            })
    }

    /// Count active sessions for a user, optionally excluding sessions from a
    /// specific device. Excluding the caller's device is correct when checking
    /// before `insert()`, since insert() replaces any existing session for that
    /// device and it shouldn't count toward the limit.
    pub fn count_for_user(&self, user_id: Uuid, exclude_device: Option<&str>) -> usize {
        self.sessions
            .iter()
            .filter(|e| {
                let s = e.value();
                s.user_id == user_id
                    && exclude_device.map_or(true, |d| s.device_id != d)
            })
            .count()
    }

    /// Update a session in-place via a closure.
    pub fn update<F: FnOnce(&mut PlaybackSession)>(&self, id: &str, f: F) {
        if let Some(mut entry) = self
            .sessions
            .get_mut(id)
        {
            f(entry.value_mut());
        }
    }

    /// Record the playback method selected by a server stream endpoint.
    /// Update a claimed client session immediately; if no session exists or
    /// only an unclaimed HLS stub exists, keep the method pending for `start`.
    pub fn record_server_play_method(&self, id: &str, served: ServedPlayback) {
        let _handoff = self
            .handoff
            .lock()
            .expect("handoff lock is not poisoned");
        // HLS may attach an unclaimed transcode stub (nil user/item) before
        // the playback-start report; keep the method pending for that too.
        let claimed = self
            .sessions
            .get_mut(id)
            .is_some_and(|mut session| {
                session.play_method = Some(
                    served
                        .play_method()
                        .to_string(),
                );
                session.served = Some(served.clone());
                !(session
                    .user_id
                    .is_nil()
                    && session
                        .item_id
                        .is_nil())
            });
        if claimed {
            self.pending_play_methods
                .remove(id);
        } else {
            self.pending_play_methods
                .insert(id.to_string(), (Utc::now(), served));
        }
    }

    /// Update `last_activity` on the session.
    pub fn ping(&self, id: &str) {
        self.update(id, |s| s.last_activity = Utc::now());
    }

    /// Attach a transcode session. If no playback session exists yet (the client
    /// calls master.m3u8 before POST /sessions/playing), a stub is inserted so the
    /// transcode isn't lost. `insert` will later overwrite the stub fields while
    /// preserving the transcode.
    ///
    /// The stub records the requesting device. The device's other transcodes
    /// of the same user and item are stopped: a client retrying under a new
    /// PlaySessionId may never stop the old one. Returns false, attaching
    /// nothing, once shutdown has begun (`stop_all`).
    pub async fn attach_transcode(
        &self,
        id: &str,
        device_id: &str,
        ts: Arc<tokio::sync::RwLock<TranscodeSession>>,
    ) -> bool {
        let (user_id, item_id) = {
            let t = ts
                .read()
                .await;
            (t.user_id, t.item_id)
        };
        // The std guard must not live across an await: handlers need Send.
        let others: Vec<_> = {
            let closed = self
                .handoff
                .lock()
                .expect("handoff lock is not poisoned");
            if *closed {
                return false;
            }
            let others = self
                .sessions
                .iter()
                .filter(|e| e.key() != id && e.device_id == device_id)
                .filter_map(|e| {
                    Some((
                        e.key()
                            .clone(),
                        e.transcode
                            .clone()?,
                    ))
                })
                .collect();
            if let Some(mut entry) = self
                .sessions
                .get_mut(id)
            {
                entry
                    .value_mut()
                    .transcode = Some(ts);
            } else {
                self.sessions
                    .insert(
                        id.to_string(),
                        PlaybackSession {
                            play_session_id: id.to_string(),
                            transcode: Some(ts),
                            user_id: Uuid::nil(),
                            item_id: Uuid::nil(),
                            media_source_id: None,
                            device_id: device_id.to_string(),
                            client_name: String::new(),
                            position_ticks: 0,
                            can_seek: true,
                            is_paused: false,
                            last_paused_at: None,
                            is_muted: false,
                            volume_level: None,
                            audio_stream_index: None,
                            subtitle_stream_index: None,
                            play_method: None,
                            served: None,
                            now_playing_queue: None,
                            playlist_item_id: None,
                            started_at: Utc::now(),
                            last_activity: Utc::now(),
                            group_id: None,
                            item_kind: None,
                            torrents: Vec::new(),
                        },
                    );
            }
            others
        };
        self.stop_transcodes_of(others, user_id, item_id)
            .await;
        true
    }

    /// A stop report without PlaySessionId names no transcode stub, so it ends
    /// the device's unreported transcodes of the user's item, as a retry does.
    pub async fn stop_unreported(&self, device_id: &str, user_id: Uuid, item_id: Uuid) {
        let stubs = self
            .sessions
            .iter()
            .filter(|e| e.device_id == device_id && !e.is_reported())
            .filter_map(|e| {
                Some((
                    e.key()
                        .clone(),
                    e.transcode
                        .clone()?,
                ))
            })
            .collect();
        self.stop_transcodes_of(stubs, user_id, item_id)
            .await;
    }

    /// Stops those `transcodes` (by play session) that are `user_id`'s of
    /// `item_id`.
    async fn stop_transcodes_of(
        &self,
        transcodes: Vec<(String, Arc<tokio::sync::RwLock<TranscodeSession>>)>,
        user_id: Uuid,
        item_id: Uuid,
    ) {
        // Spawned and awaited: a client abandoning this request (a retry
        // storm cancels its masters) must not cut a stop short after the
        // transcode left its slot.
        let sessions = self.clone();
        let _ = tokio::spawn(async move {
            for (other_id, other) in transcodes {
                let same = {
                    let t = other
                        .read()
                        .await;
                    t.user_id == user_id && t.item_id == item_id
                };
                if !same {
                    continue;
                }
                info!(
                    play_session_id = %other_id,
                    "Stopping the device's other transcode of the item"
                );
                if let Some(mut s) = sessions
                    .sessions
                    .get_mut(&other_id)
                    && s.transcode
                        .as_ref()
                        .is_some_and(|t| Arc::ptr_eq(t, &other))
                {
                    s.transcode = None;
                }
                kill_transcode(other).await;
            }
        })
        .await;
    }

    /// Stop and remove the transcode from a session (e.g. on seek or client stop),
    /// but keep the playback session itself alive.
    pub async fn stop_transcode(&self, id: &str) {
        let ts = self
            .sessions
            .get_mut(id)
            .and_then(|mut e| {
                e.value_mut()
                    .transcode
                    .take()
            });
        if let Some(ts) = ts {
            kill_transcode(ts).await;
        }
    }

    /// Stop the transcode (if any) and remove the playback session entirely.
    /// Returns the removed session so callers can read final position/item data.
    pub async fn stop(&self, id: &str) -> Option<PlaybackSession> {
        // Also release references captured before a playback-start report.
        let _handoff = self
            .handoff
            .lock()
            .expect("handoff lock is not poisoned");
        self.pending_torrents
            .remove(id);
        self.pending_play_methods
            .remove(id);
        let (_, session) = self
            .sessions
            .remove(id)?;
        drop(_handoff);
        if let Some(ts) = session
            .transcode
            .clone()
        {
            kill_transcode(ts).await;
        }
        Some(session)
    }

    /// Capture the source selected by the stream handler, never resolve it
    /// again at stop time (a group's candidates may have changed by then).
    ///
    /// Once playback has started, the lease belongs directly to its session.
    /// Before that report arrives, it is held briefly and handed off by insert.
    pub async fn retain_torrent(
        &self,
        id: &str,
        torrent: &Arc<crate::torrent::TorrentManager>,
        hash: &str,
    ) {
        let lease = torrent
            .acquire(hash)
            .await;
        let _handoff = self
            .handoff
            .lock()
            .expect("handoff lock is not poisoned");
        if let Some(mut session) = self
            .sessions
            .get_mut(id)
        {
            retain_lease(&mut session.torrents, lease);
        } else {
            let mut entry = self
                .pending_torrents
                .entry(id.to_string())
                .or_insert_with(|| (Utc::now(), Vec::new()));
            entry.0 = Utc::now();
            retain_lease(&mut entry.1, lease);
        }
    }

    /// Path where a given HLS segment lives on disk (used for disk-based recovery).
    pub async fn segment_path(
        &self,
        play_session_id: &str,
        segment_id: &str,
    ) -> PathBuf {
        let session_dir = self
            .base_dir
            .join(play_session_id);

        if let Ok(mut entries) = tokio::fs::read_dir(&session_dir).await {
            let mut latest_dir: Option<(PathBuf, std::time::SystemTime)> = None;
            while let Ok(Some(entry)) = entries
                .next_entry()
                .await
            {
                if let Ok(metadata) = entry
                    .metadata()
                    .await
                {
                    if metadata.is_dir() {
                        let modified = metadata
                            .modified()
                            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                        if latest_dir
                            .as_ref()
                            .map_or(true, |(_, max)| modified > *max)
                        {
                            latest_dir = Some((entry.path(), modified));
                        }
                    }
                }
            }
            if let Some((dir, _)) = latest_dir {
                return dir.join(format!("{}.ts", segment_id));
            }
        }

        session_dir.join(format!("{}.ts", segment_id))
    }

    pub fn base_dir(&self) -> &std::path::Path {
        &self.base_dir
    }

    /// Reported playbacks per [`MetricPlayMethod`], every method included
    /// (zero when none), for the `remux.playback.sessions` gauge.
    pub fn play_method_counts(&self) -> [(MetricPlayMethod, u64); 4] {
        let mut counts = MetricPlayMethod::ALL.map(|m| (m, 0));
        for session in self
            .sessions
            .iter()
            .filter(|e| e.is_reported())
        {
            let method = MetricPlayMethod::of(&session);
            if let Some((_, n)) = counts
                .iter_mut()
                .find(|(m, _)| *m == method)
            {
                *n += 1;
            }
        }
        counts
    }

    pub fn active_session_ids(&self) -> Vec<String> {
        self.sessions
            .iter()
            .map(|e| {
                e.key()
                    .clone()
            })
            .collect()
    }

    /// Server shutdown: refuse new transcodes, then stop every session,
    /// giving up after 10 s.
    pub async fn stop_all(&self) {
        let ids = {
            let mut closed = self
                .handoff
                .lock()
                .expect("handoff lock is not poisoned");
            *closed = true;
            self.active_session_ids()
        };
        let stop = futures::future::join_all(
            ids.iter()
                .map(|id| self.stop(id)),
        );
        if tokio::time::timeout(Duration::from_secs(10), stop)
            .await
            .is_err()
        {
            warn!("timed out stopping playback sessions");
        }
    }

    /// Undo `stop_all`'s refusal of new transcodes, for a process that keeps
    /// serving after all (a restart that failed to spawn its successor).
    pub fn reopen(&self) {
        *self
            .handoff
            .lock()
            .expect("handoff lock is not poisoned") = false;
    }

    /// Spawn a background task that reaps sessions idle longer than `max_age`.
    pub fn spawn_cleanup_task(
        self,
        interval: Duration,
        max_age: Duration,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker
                    .tick()
                    .await;
                let cutoff = Utc::now()
                    - chrono::Duration::from_std(max_age).unwrap_or_default();
                let stale: Vec<String> = self
                    .sessions
                    .iter()
                    .filter(|e| {
                        e.value()
                            .last_activity
                            < cutoff
                    })
                    .map(|e| {
                        e.key()
                            .clone()
                    })
                    .collect();
                for id in stale {
                    info!("Cleaning up idle session: {}", id);
                    self.stop(&id)
                        .await;
                }
                // Requests that never received a playback-start report must
                // not retain a torrent forever. Active responses still own
                // their own reference when this pending entry expires.
                let _handoff = self
                    .handoff
                    .lock()
                    .expect("handoff lock is not poisoned");
                self.pending_torrents
                    .retain(|_, (seen, _)| *seen >= cutoff);
                self.pending_play_methods
                    .retain(|_, (seen, _)| *seen >= cutoff);
                self.ended
                    .retain(|_, at| Utc::now() - *at < ENDED_KEPT);
            }
        })
    }
}

fn retain_leases(
    target: &mut Vec<Arc<crate::torrent::TorrentLease>>,
    leases: Vec<Arc<crate::torrent::TorrentLease>>,
) {
    for lease in leases {
        retain_lease(target, lease);
    }
}

fn retain_lease(
    target: &mut Vec<Arc<crate::torrent::TorrentLease>>,
    lease: Arc<crate::torrent::TorrentLease>,
) {
    if !target
        .iter()
        .any(|existing| Arc::ptr_eq(existing, &lease))
    {
        target.push(lease);
    }
}

/// Kill an ffmpeg process and wait for it to exit before returning.
async fn kill_transcode(ts: Arc<tokio::sync::RwLock<TranscodeSession>>) {
    let (kill_tx, wait_done, output_dir) = {
        let mut s = ts
            .write()
            .await;
        s.stopped = true;
        (
            s.kill_tx
                .take(),
            s.wait_done
                .clone(),
            s.output_dir
                .clone(),
        )
    };
    if let Some(kill_tx) = kill_tx {
        let notification = wait_done.notified();
        let _ = kill_tx.send(());
        notification.await;
    }
    let _ = tokio::fs::remove_dir_all(&output_dir).await;
}

/// Clamp a client-reported play method to what this user's permissions allow,
/// so a session never records processing the server would refuse to do.
async fn constrain_client_play_method(
    db: &sqlx::SqlitePool,
    user: &db::User,
    method: Option<PlayMethod>,
) -> Option<PlayMethod> {
    let method = method?;
    let encoding = db::Settings::get_encoding_config(db)
        .await
        .unwrap_or_default();
    Some(
        PlaybackPermissions::for_user(&encoding, Some(user))
            .constrain_reported_method(method),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream switch's session takes the torrent its master.m3u8 picked and
    /// ends the device's other sessions, but not those of another device.
    #[tokio::test]
    async fn a_switched_session_replaces_the_devices_others() {
        let dir = tempfile::tempdir().unwrap();
        let torrents = Arc::new(
            crate::torrent::TorrentManager::new(
                dir.path()
                    .join("data"),
                dir.path()
                    .join("cache"),
                None,
                true,
                None,
            )
            .await
            .unwrap(),
        );
        let sessions = PlaybackSessionManager::new(dir.path());
        let item = Uuid::new_v4();
        sessions
            .retain_torrent(
                "after",
                &torrents,
                "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            )
            .await;
        for (id, item, device) in [
            ("before", item, "tv"),
            ("after", item, "tv"),
            ("other", Uuid::new_v4(), "tv"),
            ("phone", item, "phone"),
        ] {
            let mut session = PlaybackSession::playing_for_test(id, item, None);
            session.device_id = device.into();
            // Not `insert`: that is the start report a switch doesn't send.
            sessions
                .sessions
                .insert(id.into(), session);
        }

        sessions
            .replace_switched("tv", "after")
            .await;

        let mut left = sessions.active_session_ids();
        left.sort();
        assert_eq!(left, ["after", "phone"]);
        assert_eq!(
            sessions
                .get("after")
                .unwrap()
                .torrents
                .len(),
            1
        );
        torrents
            .shutdown()
            .await;
    }

    #[test]
    fn ffmpeg_track_names_the_codec_the_client_receives() {
        assert_eq!(
            FfmpegTrack::new(&"copy".into(), Some("hevc")),
            FfmpegTrack {
                codec: Some("hevc".to_string()),
                copied: true,
            }
        );
        assert_eq!(
            FfmpegTrack::new(&"h264".into(), Some("hevc")),
            FfmpegTrack {
                codec: Some("h264".to_string()),
                copied: false,
            }
        );
        // No source video: nothing to name, so clients see audio-only output.
        assert_eq!(
            FfmpegTrack::new(&"copy".into(), None),
            FfmpegTrack {
                codec: None,
                copied: true,
            }
        );
        // A remux is still FFmpeg output, but its video is the source's.
        let remux = ServedPlayback::Ffmpeg {
            video: FfmpegTrack::new(&"copy".into(), Some("hevc")),
            audio: FfmpegTrack::new(&"copy".into(), Some("eac3")),
            progress: None,
        };
        assert_eq!(remux.play_method(), PlayMethod::Transcode);
        assert!(remux.video_copied());
    }

    #[tokio::test]
    async fn sessions_are_counted_by_how_they_reach_the_client() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = PlaybackSessionManager::new(temp.path());
        let remuxed = ServedPlayback::Ffmpeg {
            video: FfmpegTrack::new(&"copy".into(), Some("hevc")),
            audio: FfmpegTrack::new(&"aac".into(), Some("dts")),
            progress: None,
        };
        for (id, reported, served) in [
            (
                "direct",
                PlayMethod::DirectPlay,
                Some(ServedPlayback::Direct),
            ),
            ("remux", PlayMethod::Transcode, Some(remuxed)),
            ("transcode", PlayMethod::DirectPlay, Some(transcoded())),
            // Nothing served yet: the client's report counts.
            ("reported", PlayMethod::DirectStream, None),
        ] {
            if let Some(served) = served {
                sessions.record_server_play_method(id, served);
            }
            sessions
                .insert(playback_session(id, reported))
                .await;
        }
        let mut unreported = playback_session("stub", PlayMethod::Transcode);
        unreported.item_id = Uuid::nil();
        sessions
            .insert(unreported)
            .await;

        let counts: Vec<(&str, u64)> = sessions
            .play_method_counts()
            .into_iter()
            .map(|(m, n)| (m.into(), n))
            .collect();
        assert_eq!(
            counts,
            vec![
                ("direct_play", 1),
                ("remux", 2),
                ("transcode", 1),
                ("unknown", 0)
            ]
        );
    }

    #[tokio::test]
    async fn the_sessions_gauge_is_exported_per_play_method() {
        use opentelemetry::metrics::MeterProvider as _;
        let temp = tempfile::tempdir().unwrap();
        let sessions = PlaybackSessionManager::new(temp.path());
        sessions
            .insert(playback_session("a", PlayMethod::DirectPlay))
            .await;
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
            .with_reader(
                opentelemetry_sdk::metrics::PeriodicReader::builder(exporter.clone())
                    .build(),
            )
            .build();
        register_metrics(&provider.meter("test"), sessions);
        provider
            .force_flush()
            .unwrap();
        let names: Vec<String> = exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(|rm| rm.scope_metrics())
            .flat_map(|sm| sm.metrics())
            .map(|m| {
                m.name()
                    .to_string()
            })
            .collect();
        assert!(
            names.contains(&"remux.playback.sessions".to_string()),
            "{names:?}"
        );
        provider
            .shutdown()
            .unwrap();
    }

    fn transcoded() -> ServedPlayback {
        ServedPlayback::Ffmpeg {
            video: FfmpegTrack::new(&"h264".into(), Some("hevc")),
            audio: FfmpegTrack::new(&"aac".into(), Some("dts")),
            progress: None,
        }
    }

    fn playback_session(id: &str, method: PlayMethod) -> PlaybackSession {
        PlaybackSession {
            play_session_id: id.to_string(),
            user_id: Uuid::nil(),
            item_id: Uuid::new_v4(),
            media_source_id: None,
            device_id: String::new(),
            client_name: String::new(),
            position_ticks: 0,
            can_seek: true,
            is_paused: false,
            last_paused_at: None,
            is_muted: false,
            volume_level: None,
            audio_stream_index: None,
            subtitle_stream_index: None,
            play_method: Some(method.to_string()),
            served: None,
            now_playing_queue: None,
            playlist_item_id: None,
            started_at: Utc::now(),
            last_activity: Utc::now(),
            transcode: None,
            group_id: None,
            item_kind: None,
            torrents: Vec::new(),
        }
    }

    #[tokio::test]
    async fn play_method_handoff_works_when_server_records_first() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = PlaybackSessionManager::new(temp.path());
        let id = "server-first";

        sessions.record_server_play_method(id, transcoded());
        sessions
            .insert(playback_session(id, PlayMethod::DirectPlay))
            .await;

        assert_eq!(
            sessions
                .get(id)
                .and_then(|session| session.play_method),
            Some(PlayMethod::Transcode.to_string())
        );
        assert!(
            sessions
                .get(id)
                .is_some_and(|session| session.served == Some(transcoded()))
        );
        assert!(
            !sessions
                .pending_play_methods
                .contains_key(id)
        );

        sessions
            .insert(playback_session(id, PlayMethod::DirectPlay))
            .await;
        assert_eq!(
            sessions
                .get(id)
                .and_then(|session| session.play_method),
            Some(PlayMethod::Transcode.to_string())
        );
        assert!(
            sessions
                .get(id)
                .is_some_and(|session| session.served == Some(transcoded()))
        );
    }

    /// GHSA-xxxr: a report from another user with someone's play session id
    /// leaves that session alone; a stub with no user is still taken over.
    #[tokio::test]
    async fn a_play_session_stays_with_the_user_who_started_it() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = PlaybackSessionManager::new(temp.path());
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());
        let started_by = |id: &str, user: Uuid| PlaybackSession {
            user_id: user,
            ..playback_session(id, PlayMethod::DirectPlay)
        };

        sessions
            .insert(started_by("p1", alice))
            .await;
        sessions
            .insert(started_by("p1", bob))
            .await;
        assert_eq!(
            sessions
                .get("p1")
                .map(|s| s.user_id),
            Some(alice)
        );

        // A transcode stub has no user yet: its start report takes it.
        sessions
            .insert(playback_session("p2", PlayMethod::Transcode))
            .await;
        sessions
            .insert(started_by("p2", bob))
            .await;
        assert_eq!(
            sessions
                .get("p2")
                .map(|s| s.user_id),
            Some(bob)
        );
    }

    #[tokio::test]
    async fn play_method_handoff_works_when_client_records_first() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = PlaybackSessionManager::new(temp.path());
        let id = "client-first";

        sessions
            .insert(playback_session(id, PlayMethod::DirectPlay))
            .await;
        sessions.record_server_play_method(id, ServedPlayback::Direct);
        sessions.record_server_play_method(id, transcoded());

        assert_eq!(
            sessions
                .get(id)
                .and_then(|session| session.play_method),
            Some(PlayMethod::Transcode.to_string())
        );
        assert!(
            sessions
                .get(id)
                .is_some_and(|session| session.served == Some(transcoded()))
        );
        assert!(
            !sessions
                .pending_play_methods
                .contains_key(id)
        );
    }

    #[tokio::test]
    async fn play_method_handoff_survives_an_unclaimed_transcode_stub() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = PlaybackSessionManager::new(temp.path());
        let id = "transcode-stub-first";
        let mut stub = playback_session(id, PlayMethod::DirectPlay);
        stub.user_id = Uuid::nil();
        stub.item_id = Uuid::nil();

        sessions
            .insert(stub)
            .await;
        sessions.record_server_play_method(id, transcoded());
        assert!(
            sessions
                .pending_play_methods
                .contains_key(id)
        );

        sessions
            .insert(playback_session(id, PlayMethod::DirectPlay))
            .await;
        assert_eq!(
            sessions
                .get(id)
                .and_then(|session| session.play_method),
            Some(PlayMethod::Transcode.to_string())
        );
        assert!(
            !sessions
                .pending_play_methods
                .contains_key(id)
        );
    }
}
