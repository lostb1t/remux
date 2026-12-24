use crate::{
    api, db,
    device_profile::{DeviceProfileExt, SubtitleCodec, VideoCodec},
    playback::{codec::CodecTarget, session::SegmentContainer},
};
use remux_sdks::remux::{
    DlnaProfileType, EmbeddedSubtitleHandling, EncodingOptions, PlayMethod,
    TranscodingProtocol,
};
use uuid::Uuid;

/// Effective playback-processing permissions for a request.
///
/// Server-wide encoding settings and per-user policy are deliberately combined
/// here so playback negotiation and the endpoints that actually start FFmpeg
/// cannot disagree about what is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackPermissions {
    pub remuxing: bool,
    pub video_transcoding: bool,
    pub audio_transcoding: bool,
}

/// Everything allowed, as with no server setting or user policy against it.
impl Default for PlaybackPermissions {
    fn default() -> Self {
        Self {
            remuxing: true,
            video_transcoding: true,
            audio_transcoding: true,
        }
    }
}

impl PlaybackPermissions {
    /// Whether playing a source with these transcode `reasons` needs a step
    /// these permissions turn off: re-encoding its video, converting its
    /// audio, or (with nothing to re-encode) remuxing it into another
    /// container. Playback then serves the source as it is, which the
    /// device can't play. A subtitle burn-in doesn't count: without video
    /// transcoding playback leaves the subtitle out instead.
    pub fn forbid(self, reasons: &remux_sdks::remux::TranscodeReasons) -> bool {
        use remux_sdks::remux::TranscodeReason;
        let reasons = || {
            reasons
                .0
                .iter()
                .filter(|reason| {
                    !matches!(reason, TranscodeReason::SubtitleCodecNotSupported(_))
                })
        };
        let video = reasons().any(|reason| {
            reason.is_video()
                || matches!(reason, TranscodeReason::ContainerBitrateExceedsLimit)
        });
        let audio = reasons().any(TranscodeReason::is_audio);
        let remux_only = !video
            && !audio
            && reasons()
                .next()
                .is_some();
        (video && !self.video_transcoding)
            || (audio && !self.audio_transcoding)
            || (remux_only && !self.remuxing)
    }

    pub(crate) fn for_user(
        encoding: &EncodingOptions,
        user: Option<&db::User>,
    ) -> Self {
        let policy = user.and_then(|user| {
            user.policy
                .as_ref()
        });

        Self {
            remuxing: encoding
                .enable_remuxing
                .unwrap_or(true)
                && policy
                    .map(|p| p.enable_playback_remuxing)
                    .unwrap_or(true),
            video_transcoding: encoding
                .enable_video_transcoding
                .unwrap_or(true)
                && policy
                    .map(|p| p.enable_video_playback_transcoding)
                    .unwrap_or(true),
            audio_transcoding: encoding
                .enable_audio_transcoding
                .unwrap_or(true)
                && policy
                    .map(|p| p.enable_audio_playback_transcoding)
                    .unwrap_or(true),
        }
    }

    /// `audio_passthrough`: the requested audio codec equals the source's and
    /// no downmix or bitrate reduction is needed (see `audio_is_passthrough`).
    /// Resolve requested codecs and subtitle burn-in through the server/user
    /// permissions. Video resolves to `copy` or `h264` (burn-in forces a
    /// re-encode); disabled encoders become stream-copy requests. If that
    /// leaves a pure remux while remuxing is disabled, the caller must serve
    /// the source via direct play instead of starting FFmpeg.
    pub(crate) fn resolve_codecs(
        self,
        requested_video: &str,
        requested_audio: &str,
        audio_passthrough: bool,
        subtitle_burn_requested: bool,
    ) -> ResolvedPlaybackCodecs {
        let burn_subtitle = subtitle_burn_requested && self.video_transcoding;
        let requested_video = CodecTarget::from(requested_video);
        let requested_audio = CodecTarget::from(requested_audio);
        let video = if burn_subtitle
            || (!requested_video.is_copy() && self.video_transcoding)
        {
            CodecTarget::Transcode("h264".into())
        } else {
            CodecTarget::Copy
        };
        let audio = if self.audio_transcoding {
            requested_audio
        } else {
            CodecTarget::Copy
        };
        // Re-encoding audio into the codec it already has, without reshaping
        // it, is a pure remux in effect; the codec above is left alone so a
        // genuine AAC downmix still reaches FFmpeg when remuxing is on.
        let direct_play_only =
            video.is_copy() && (audio.is_copy() || audio_passthrough) && !self.remuxing;

        ResolvedPlaybackCodecs {
            video,
            audio,
            direct_play_only,
            burn_subtitle,
        }
    }

    pub(crate) fn processing_available(self) -> bool {
        self.remuxing || self.video_transcoding || self.audio_transcoding
    }

    /// Constrain a client-reported method to one the server is allowed to use.
    /// The stream endpoint records the exact effective method when it runs;
    /// this is the fallback for clients that report playback before requesting
    /// the media URL, or whose stream URL carries no PlaySessionId.
    /// `DirectStream` is stored as reported, like Jellyfin does.
    pub(crate) fn constrain_reported_method(self, method: PlayMethod) -> PlayMethod {
        match method {
            PlayMethod::Transcode if !self.processing_available() => {
                PlayMethod::DirectPlay
            }
            method => method,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPlaybackCodecs {
    pub video: CodecTarget,
    pub audio: CodecTarget,
    pub direct_play_only: bool,
    pub burn_subtitle: bool,
}

/// The audio track FFmpeg will map: the explicitly selected stream index,
/// otherwise the first audio track.
pub(crate) fn selected_audio_stream(
    source: &api::MediaSourceInfo,
    audio_stream_index: Option<i64>,
) -> Option<&api::MediaStream> {
    audio_stream_index
        .filter(|index| *index >= 0)
        .and_then(|index| {
            source
                .media_streams
                .iter()
                .find(|s| {
                    s.index == index && matches!(s.type_, api::MediaStreamType::Audio)
                })
        })
        .or_else(|| source.audio_stream())
}

/// True when encoding `requested_codec` would reproduce the source audio
/// as-is: same codec, and neither the channel nor bitrate cap cuts into it.
pub(crate) fn audio_is_passthrough(
    requested_codec: &str,
    source_codec: Option<&str>,
    source_channels: Option<i64>,
    source_bitrate: Option<i64>,
    max_channels: Option<i64>,
    max_bitrate: Option<i64>,
) -> bool {
    let Some(source_codec) = source_codec else {
        return false;
    };
    let exceeds = |cap: Option<i64>, source: Option<i64>| match (cap, source) {
        (Some(cap), Some(source)) => source > cap,
        (Some(_), None) => true,
        _ => false,
    };
    requested_codec.eq_ignore_ascii_case(source_codec)
        && !exceeds(max_channels, source_channels)
        && !exceeds(max_bitrate, source_bitrate)
}

/// Per-request config shared across all streams in the playback loop.
pub(crate) struct PlaybackConfig {
    pub encoding_cfg: EncodingOptions,
    pub device_profile: Option<api::DeviceProfile>,
    pub max_bitrate: Option<i64>,
    pub play_session_id: String,
    pub item_id: Uuid,
    pub subtitle_mode: EmbeddedSubtitleHandling,
    pub is_live: bool,
}

pub(crate) struct TranscodeOutcome {
    pub url: String,
    pub container: String,
    pub sub_protocol: String,
}

impl TranscodeOutcome {
    pub(crate) fn apply_to(self, source: &mut api::MediaSourceInfo) {
        source.supports_transcoding = true;
        source.transcoding_url = Some(self.url);
        source.transcoding_container = Some(self.container);
        source.transcoding_sub_protocol = self.sub_protocol;
        source.supports_direct_play = false;
        source.supports_direct_stream = false;
    }
}

/// The outcome of the transcode-vs-direct-play decision for one stream.
pub(crate) enum TranscodeDecision {
    /// Client can play directly; no transcode URL needed.
    DirectPlay,
    /// Transcode URL built; apply to the source.
    Transcode(TranscodeOutcome),
}

pub(crate) fn build_transcode_decision(
    source: &api::MediaSourceInfo,
    reasons: &api::TranscodeReasons,
    effective_sub_idx: Option<i64>,
    q: &api::PlaybackInfoQuery,
    session: &db::auth::AuthSession,
    cfg: &PlaybackConfig,
    allow_subtitle_extraction: bool,
) -> TranscodeDecision {
    let transcode_required = !reasons.is_empty()
        || !q
            .enable_direct_play
            .unwrap_or(true)
        || !q
            .enable_direct_stream
            .unwrap_or(true);
    if !transcode_required
        || !q
            .enable_transcoding
            .unwrap_or(true)
    {
        return TranscodeDecision::DirectPlay;
    }

    let permissions =
        PlaybackPermissions::for_user(&cfg.encoding_cfg, Some(&session.user));

    // Only take the audio path when the source explicitly has audio streams
    // but NO video stream. An empty media_streams (unprobed skip-probe
    // candidate) should default to the video path — the item being played
    // is a movie/episode, not a music track.
    let has_audio = source
        .audio_stream()
        .is_some();
    let has_video = source
        .video_stream()
        .is_some();
    if has_audio && !has_video {
        // Without audio transcoding this would be a pure remux.
        if !permissions.audio_transcoding && !permissions.remuxing {
            return TranscodeDecision::DirectPlay;
        }
        return TranscodeDecision::Transcode(build_audio_transcode(
            source,
            q,
            session,
            cfg,
            permissions.audio_transcoding,
        ));
    }
    build_video_transcode(
        source,
        reasons,
        effective_sub_idx,
        q,
        session,
        cfg,
        permissions,
        allow_subtitle_extraction,
    )
}

fn build_audio_transcode(
    source: &api::MediaSourceInfo,
    q: &api::PlaybackInfoQuery,
    session: &db::auth::AuthSession,
    cfg: &PlaybackConfig,
    audio_transcoding: bool,
) -> TranscodeOutcome {
    let trans_profile = cfg
        .device_profile
        .as_ref()
        .and_then(|p| p.audio_transcoding_profile());
    let container = trans_profile
        .and_then(|p| {
            p.container
                .as_ref()
                .map(|c| c.to_string())
        })
        .unwrap_or_else(|| "mp3".to_string());
    let audio_codec = if audio_transcoding {
        trans_profile
            .and_then(|p| {
                p.audio_codec
                    .as_ref()
            })
            .and_then(|c| c.first())
            .map(|c| c.to_string())
            .unwrap_or_else(|| "aac".to_string())
    } else {
        "copy".to_string()
    };
    let start_time = q
        .start_time_ticks
        .map(|t| format!("&StartTimeTicks={t}"))
        .unwrap_or_default();

    TranscodeOutcome {
        url: format!(
            "/videos/{}/stream.{}?MediaSourceId={}&AudioCodec={}{}&ApiKey={}",
            cfg.item_id,
            container,
            source.id,
            audio_codec,
            start_time,
            session
                .device
                .access_token
                .expose(),
        ),
        container,
        sub_protocol: "http".to_string(),
    }
}

fn build_video_transcode(
    source: &api::MediaSourceInfo,
    reasons: &api::TranscodeReasons,
    effective_sub_idx: Option<i64>,
    q: &api::PlaybackInfoQuery,
    session: &db::auth::AuthSession,
    cfg: &PlaybackConfig,
    permissions: PlaybackPermissions,
    allow_subtitle_extraction: bool,
) -> TranscodeDecision {
    let needs_video_transcode = reasons
        .0
        .iter()
        .any(api::TranscodeReason::is_video)
        || reasons.contains(&api::TranscodeReason::ContainerBitrateExceedsLimit);
    let needs_audio_transcode = reasons
        .0
        .iter()
        .any(api::TranscodeReason::is_audio);
    let subtitle_method = subtitle_burn_method(
        source,
        effective_sub_idx,
        &cfg.subtitle_mode,
        &cfg.device_profile,
        allow_subtitle_extraction,
    );

    // When an encoder is not allowed (server setting or user policy), fall
    // through with copy — remux the container and transcode the other stream
    // as needed rather than dropping the source entirely.
    let codecs = permissions.resolve_codecs(
        if needs_video_transcode {
            "h264"
        } else {
            "copy"
        },
        if needs_audio_transcode { "aac" } else { "copy" },
        false,
        subtitle_method == Some(api::SubtitleDeliveryMethod::Encode),
    );
    if codecs.direct_play_only {
        return TranscodeDecision::DirectPlay;
    }
    // Burn-in requires video re-encoding; drop it when encoding is disabled.
    // A dropped burn falls back to HLS subtitle renditions when the
    // profile declares them: the receiver can render them itself, which
    // needs no re-encode at all.
    let subtitle_method = subtitle_method
        .filter(|m| *m != api::SubtitleDeliveryMethod::Encode || codecs.burn_subtitle)
        .or_else(|| {
            subtitle_hls_method(
                source,
                effective_sub_idx,
                &cfg.device_profile,
                cfg.is_live,
                allow_subtitle_extraction,
                q.subtitle_method == Some(api::SubtitleDeliveryMethod::Hls),
            )
        });
    let (video_codec, audio_codec) = (codecs.video, codecs.audio);

    // Jellyfin Web advertises both fMP4 and MPEG-TS HLS profiles. Jellyfin
    // selects TS for live H.264; match the profile to our HLS output, which
    // is TS except when copying HEVC as fMP4/CMAF.
    let is_hevc_copy = video_codec.is_copy()
        && source
            .video_stream()
            .and_then(|s| {
                s.codec
                    .as_deref()
            })
            .and_then(|codec| {
                codec
                    .parse::<VideoCodec>()
                    .ok()
            })
            .is_some_and(|codec| codec.is_hevc());
    let wants_hls_subtitles = subtitle_method == Some(api::SubtitleDeliveryMethod::Hls);
    let trans_profile = cfg
        .device_profile
        .as_ref()
        .and_then(|profile| {
            if wants_hls_subtitles
                && let Some(hls) = profile.hls_video_transcoding_profile()
            {
                // A subtitle rendition only exists in an HLS master, so the
                // client's transcoding-profile order must not pick a
                // progressive output for one.
                return Some(hls);
            }
            if cfg.is_live && !is_hevc_copy {
                profile
                    .transcoding_profiles
                    .iter()
                    .find(|candidate| {
                        matches!(candidate.type_, Some(DlnaProfileType::Video))
                            && matches!(
                                candidate.protocol,
                                Some(TranscodingProtocol::Hls)
                            )
                            && candidate
                                .container
                                .as_ref()
                                .is_some_and(|container| {
                                    container
                                        .to_string()
                                        .split(',')
                                        .any(|value| {
                                            value
                                                .trim()
                                                .eq_ignore_ascii_case("ts")
                                        })
                                })
                    })
                    .or_else(|| profile.video_transcoding_profile())
            } else {
                profile.video_transcoding_profile()
            }
        });
    // Jellyfin copies audio into a transcode only when the transcoding
    // profile lists the source codec. Safari's HLS profile has no DTS, so a
    // copied DTS track would leave its segments unplayable.
    let source_audio_codec = selected_audio_stream(
        source,
        q.audio_stream_index
            .or(source.default_audio_stream_index),
    )
    .and_then(|s| {
        s.codec
            .as_deref()
    });
    let mut reasons = reasons.clone();
    let audio_codec = if audio_codec.is_copy()
        && permissions.audio_transcoding
        && !crate::api::hls::client_accepts_audio(
            source_audio_codec,
            trans_profile.and_then(|p| {
                p.audio_codec
                    .as_deref()
            }),
        ) {
        reasons.insert(api::TranscodeReason::AudioCodecNotSupported(format!(
            "source={}",
            source_audio_codec.unwrap_or_default()
        )));
        CodecTarget::Transcode("aac".into())
    } else {
        audio_codec
    };
    let (container, protocol) = trans_profile
        .map(|p| {
            (
                p.container
                    .as_ref()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "ts".to_string()),
                p.protocol
                    .as_ref()
                    .map(|pr| pr.to_string())
                    .unwrap_or_else(|| "hls".to_string()),
            )
        })
        .unwrap_or_else(|| ("ts".to_string(), "hls".to_string()));
    // No HLS output means no master for a rendition: never put
    // SubtitleMethod=Hls on a progressive /stream URL.
    let subtitle_method =
        if wants_hls_subtitles && !protocol.eq_ignore_ascii_case("hls") {
            None
        } else {
            subtitle_method
        };
    // HLS segments go in the container the client's HLS profiles prefer, the
    // way Jellyfin picks it, and the session is told on the URL.
    let segment_container = protocol
        .eq_ignore_ascii_case("hls")
        .then(|| {
            let audio_index = q
                .audio_stream_index
                .or(source.default_audio_stream_index);
            let source_audio = source
                .media_streams
                .iter()
                .filter(|s| matches!(s.type_, api::MediaStreamType::Audio))
                .find(|s| audio_index.is_none_or(|i| s.index == i));
            SegmentContainer::for_client(
                cfg.device_profile
                    .as_ref(),
                video_codec.is_copy(),
                source
                    .video_stream()
                    .and_then(|s| {
                        s.codec
                            .as_deref()
                    }),
                audio_codec.is_copy(),
                source_audio.and_then(|s| {
                    s.codec
                        .as_deref()
                }),
                cfg.is_live,
            )
        });
    let container = segment_container.map_or(container, |c| {
        c.as_query()
            .to_string()
    });

    // If policy constraints reduced both codecs to copy, this would be a no-op
    // remux. If the source container already matches the transcoding target
    // there is nothing to do — upgrade to direct play.
    //
    // Only when the device can play that container as is. The transcoding
    // profile's "ts" can mean HLS segments (the web client), which says nothing
    // about the raw TS stream a source in "ts" is: a container the device's
    // direct-play profiles do not list (`ContainerNotSupported`) must be
    // transcoded, here remuxed to HLS, not handed over raw.
    let needs_hevc_retag = reasons.contains(
        &api::TranscodeReason::VideoCodecTagNotSupported(String::new()),
    );
    let needs_stream_filter =
        reasons.contains(&api::TranscodeReason::StreamCountExceedsLimit(String::new()));
    let container_not_playable =
        reasons.contains(&api::TranscodeReason::ContainerNotSupported(String::new()));
    if video_codec.is_copy()
        && audio_codec.is_copy()
        && !needs_hevc_retag
        && !needs_stream_filter
        && !container_not_playable
        // A rendition lives in the HLS master: serving the source container
        // as it is would drop the subtitle the request asked for.
        && subtitle_method != Some(api::SubtitleDeliveryMethod::Hls)
    {
        let src = source
            .container
            .as_ref()
            .map(|c| c.to_string())
            .unwrap_or_default()
            .to_lowercase();
        if src == container.to_lowercase() {
            return TranscodeDecision::DirectPlay;
        }
    }

    let bitrate = cfg
        .max_bitrate
        .map(|b| format!("&MaxStreamingBitrate={b}"))
        .unwrap_or_default();
    let reasons_param = reasons
        .to_query_value()
        .map(|v| format!("&TranscodeReasons={v}"))
        .unwrap_or_default();
    let audio_idx = q
        .audio_stream_index
        .or(source.default_audio_stream_index)
        .map(|i| format!("&AudioStreamIndex={i}"))
        .unwrap_or_default();
    let sub_idx = effective_sub_idx
        .map(|i| format!("&SubtitleStreamIndex={i}"))
        .unwrap_or_default();
    let sub_method = subtitle_method
        .map(|m| format!("&SubtitleMethod={m}"))
        .unwrap_or_default();
    // The HLS request carries no PlaybackInfo body, so a channel cap the
    // client asked for there has to travel on the URL.
    let max_channels = q
        .max_audio_channels
        .filter(|&c| c > 0)
        .map(|c| format!("&TranscodingMaxAudioChannels={c}"))
        .unwrap_or_default();
    let start_time = q
        .start_time_ticks
        .map(|t| format!("&StartTimeTicks={t}"))
        .unwrap_or_default();
    // The DeviceProfile only exists on this request, but the tag is needed
    // later when the HLS session builds its ffmpeg args — carry the resolved
    // value on the URL, like every other per-playback decision above. Only a
    // stream copy of HEVC has a sample entry to write, so nothing else carries
    // the parameter.
    let video_codec_tag = q
        .device_profile
        .as_ref()
        .filter(|_| is_hevc_copy)
        .map(|p| format!("&VideoCodecTag={}", p.hevc_copy_tag(source)))
        .unwrap_or_default();
    // A re-encode is sized to what the client's profile allows, as Jellyfin
    // does; the HLS request has no profile of its own, so the size travels on
    // the URL. A copy keeps the source's size.
    let (max_width, max_height) = match (
        &video_codec,
        cfg.device_profile
            .as_ref(),
    ) {
        (CodecTarget::Transcode(codec), Some(profile)) => {
            profile.transcode_size_limit(source, codec)
        }
        _ => (None, None),
    };
    let max_size = max_width
        .map(|w| format!("&MaxWidth={w}"))
        .into_iter()
        .chain(max_height.map(|h| format!("&MaxHeight={h}")))
        .collect::<String>();

    let url = if let Some(segment_container) = segment_container {
        format!(
            "/videos/{}/master.m3u8?PlaySessionId={}&MediaSourceId={}&VideoCodec={}&AudioCodec={}&SegmentContainer={}{}{}{}{}{}{}{}{}{}&ApiKey={}",
            cfg.item_id,
            cfg.play_session_id,
            source.id,
            video_codec,
            audio_codec,
            segment_container.as_query(),
            bitrate,
            reasons_param,
            audio_idx,
            sub_idx,
            sub_method,
            start_time,
            max_channels,
            video_codec_tag,
            max_size,
            session
                .device
                .access_token
                .expose(),
        )
    } else {
        format!(
            "/videos/{}/stream.{}?PlaySessionId={}&MediaSourceId={}&VideoCodec={}&AudioCodec={}{}{}{}{}{}{}{}{}{}&ApiKey={}",
            cfg.item_id,
            container,
            cfg.play_session_id,
            source.id,
            video_codec,
            audio_codec,
            bitrate,
            reasons_param,
            audio_idx,
            sub_idx,
            sub_method,
            start_time,
            max_channels,
            video_codec_tag,
            max_size,
            session
                .device
                .access_token
                .expose(),
        )
    };

    TranscodeDecision::Transcode(TranscodeOutcome {
        url,
        container,
        sub_protocol: protocol,
    })
}

/// Determines if a subtitle stream should be burned in by FFmpeg.
fn subtitle_burn_method(
    source: &api::MediaSourceInfo,
    effective_sub_idx: Option<i64>,
    subtitle_mode: &EmbeddedSubtitleHandling,
    device_profile: &Option<api::DeviceProfile>,
    allow_extraction: bool,
) -> Option<api::SubtitleDeliveryMethod> {
    let stream = effective_sub_idx.and_then(|idx| {
        source
            .media_streams
            .iter()
            .find(|s| {
                s.index == idx && matches!(s.type_, api::MediaStreamType::Subtitle)
            })
    })?;

    if stream.is_external
        || stream.is_text_subtitle_stream
        || *subtitle_mode != EmbeddedSubtitleHandling::Burn
    {
        return None;
    }

    // Same rule `subtitle_burn_reason` and `apply_subtitle_delivery` use, so
    // the URL asks for burn-in exactly when the stream is marked `Encode`.
    let codec = stream
        .codec
        .as_deref()
        .unwrap_or("");
    let not_in_profile = !crate::device_profile::subtitle_codec_deliverable(
        &SubtitleCodec::from_codec_name(codec),
        device_profile.as_ref(),
        allow_extraction,
    );

    if not_in_profile {
        Some(api::SubtitleDeliveryMethod::Encode)
    } else {
        None
    }
}

/// Whether the transcoding URL should ask for HLS subtitle renditions
/// instead of leaving the subtitle to sidecar delivery: a text subtitle
/// is selected, this is not a live stream (rendition playlists are static
/// VOD, as in Jellyfin), and the client asked for it either with an
/// explicit `Hls` method or by declaring WebVTT with the `Hls` method in
/// its device profile. External tracks qualify too — their cues are
/// sliced from the fetched file like embedded ones. Only consulted when
/// no burn-in was granted, so burn-in (the `Encode` method above) keeps
/// precedence.
fn subtitle_hls_method(
    source: &api::MediaSourceInfo,
    effective_sub_idx: Option<i64>,
    device_profile: &Option<api::DeviceProfile>,
    is_live: bool,
    allow_extraction: bool,
    explicit_hls: bool,
) -> Option<api::SubtitleDeliveryMethod> {
    if is_live {
        return None;
    }
    // -1 is the client's "off": no rendition, and no session to force. An
    // explicit Hls request with no index is still a rendition request (the
    // master lists every text track DEFAULT=NO); the image/extraction checks
    // below need an index and are skipped for it.
    let idx = match effective_sub_idx {
        None if explicit_hls => return Some(api::SubtitleDeliveryMethod::Hls),
        None => return None,
        Some(index) if index < 0 => return None,
        Some(index) => index,
    };
    if let Some(stream) = source
        .media_streams
        .iter()
        .find(|s| s.index == idx && matches!(s.type_, api::MediaStreamType::Subtitle))
    {
        if !stream.is_text_subtitle_stream
            || path_looks_like_image_subtitle(
                stream
                    .path
                    .as_deref()
                    .unwrap_or(""),
            )
        {
            return None;
        }
        // Embedded renditions are sliced from the extraction cache;
        // without extraction permission there is nothing to slice,
        // and emitting Hls would advertise a rendition the session
        // then cannot build (leaving the client with no subtitles).
        // External tracks need no extraction — their bytes are
        // fetched as-is.
        if !stream.is_external && !allow_extraction {
            return None;
        }
    }
    // Not found in this pre-injection stream list: the index names a
    // track injected later (add-on externals are appended after the
    // decision), which is exactly the case renditions exist for.
    // Session creation re-checks the resolved track before offering
    // it, so emitting Hls here cannot promise a rendition that
    // cannot be built for embedded tracks — those were found above.
    //
    // An explicit `SubtitleMethod=Hls` is Jellyfin's request trigger on
    // its own (`DynamicHlsHelper.AddSubtitles`): the client already said
    // it renders WebVTT in the manifest, so the profile's declaration is
    // not required again. The profile stays the trigger for clients that
    // only declared the capability.
    if explicit_hls {
        return Some(api::SubtitleDeliveryMethod::Hls);
    }
    crate::device_profile::profile_declares_subtitle_codec(
        device_profile.as_ref(),
        &SubtitleCodec::WebVtt,
        Some(api::SubtitleDeliveryMethod::Hls),
    )
    .then_some(api::SubtitleDeliveryMethod::Hls)
}

fn path_looks_like_image_subtitle(path: &str) -> bool {
    crate::conversions::path_looks_like_image_subtitle(path)
}

/// Assigns delivery URLs and methods to all subtitle streams in `source`.
// TODO: Embed is chosen from the profile alone. For a transcoded/HLS source,
// verify that the selected output actually carries the embedded track before
// advertising Embed. This is a generic delivery issue, not client-specific.
pub(crate) fn apply_subtitle_delivery(
    source: &mut api::MediaSourceInfo,
    item_id: Uuid,
    access_token: &str,
    device_profile: &Option<api::DeviceProfile>,
    subtitle_mode: EmbeddedSubtitleHandling,
    allow_extraction: bool,
    is_live: bool,
) {
    let source_id = source.id;
    for stream in source
        .media_streams
        .iter_mut()
    {
        if stream.type_ != api::MediaStreamType::Subtitle {
            continue;
        }
        let codec = stream
            .codec
            .as_deref()
            .unwrap_or_default();
        let profile_supports = |c: SubtitleCodec| -> bool {
            crate::device_profile::profile_declares_subtitle_codec(
                device_profile.as_ref(),
                &c,
                None,
            )
        };
        let profile_embeds = |c: SubtitleCodec| -> bool {
            crate::device_profile::profile_embeds_subtitle_codec(
                device_profile.as_ref(),
                &c,
            )
        };
        let parsed_codec = codec
            .parse::<SubtitleCodec>()
            .ok();
        let is_image_sub = parsed_codec
            .as_ref()
            .map(SubtitleCodec::is_image)
            .unwrap_or(false);
        let format = if stream.is_text_subtitle_stream {
            if parsed_codec == Some(SubtitleCodec::Ass)
                && profile_supports(SubtitleCodec::Ass)
            {
                "ass"
            } else {
                "vtt"
            }
        } else if profile_supports(SubtitleCodec::Pgs) {
            "sup"
        } else {
            "vtt"
        };
        let idx = stream.index;
        let external_delivery = |stream: &mut api::MediaStream| {
            stream.delivery_url = Some(format!(
                "/Videos/{item_id}/{source_id}/Subtitles/{idx}/0/Stream.{format}?ApiKey={access_token}",
            ));
            stream.delivery_method = Some(api::SubtitleDeliveryMethod::External);
            stream.is_external_url = Some(false);
        };
        // HLS subtitle renditions, Jellyfin-style: a profile that
        // declares WebVTT with the Hls method gets the track as a
        // manifest rendition (no sidecar URL — the master playlist
        // is where the player finds it), but only when this source
        // actually transcodes to HLS. Clients that don't declare
        // Hls keep the sidecar delivery below, unchanged.
        // `subtitle_to_media_stream` maps any sidecar whose path hint
        // is not vtt/srt/ass to the `webvtt` codec, so an image
        // sidecar (.sup) arrives here looking like text. The codec
        // check above misses it; the path extension does not.
        let hls_rendition = !is_image_sub
            && !is_live
            && !path_looks_like_image_subtitle(
                stream
                    .path
                    .as_deref()
                    .unwrap_or(""),
            )
            && source
                .transcoding_sub_protocol
                .eq_ignore_ascii_case("hls")
            && crate::device_profile::profile_declares_subtitle_codec(
                device_profile.as_ref(),
                &SubtitleCodec::WebVtt,
                Some(api::SubtitleDeliveryMethod::Hls),
            );
        if stream.is_external && hls_rendition {
            stream.delivery_method = Some(api::SubtitleDeliveryMethod::Hls);
            stream.delivery_url = None;
        } else if stream.is_external {
            // Already an external URL — no extraction involved, feasibility
            // is irrelevant. Matches this function's pre-existing behavior
            // for genuinely external streams (e.g. ones inserted directly,
            // not via append_external_subtitles).
            external_delivery(stream);
        } else if parsed_codec
            .as_ref()
            .map(|c| profile_embeds(c.clone()))
            .unwrap_or(false)
        {
            stream.delivery_method = Some(api::SubtitleDeliveryMethod::Embed);
        } else if hls_rendition {
            stream.delivery_method = Some(api::SubtitleDeliveryMethod::Hls);
            stream.delivery_url = None;
        } else if parsed_codec
            .as_ref()
            .is_some_and(|c| {
                crate::device_profile::subtitle_codec_deliverable(
                    c,
                    device_profile.as_ref(),
                    allow_extraction,
                )
            })
        {
            // Extraction feasible (local source, or remote with the setting
            // on) — always prefer it over burning in: lossless, and doesn't
            // force a video re-encode. Same rule the PlaybackInfo filter and
            // the burn-in reason use (`subtitle_codec_deliverable`), so a PGS
            // track is only offered as a `.sup` when the profile declares
            // External PGS support; otherwise it falls through to burn-in.
            external_delivery(stream);
        } else if is_image_sub && subtitle_mode == EmbeddedSubtitleHandling::Burn {
            // Extraction infeasible (or the client can't consume PGS
            // externally): an image subtitle can still be burned in. Text
            // subtitles have no burn-in path in the transcode pipeline, so
            // they fall through to the last branch below regardless of
            // subtitle_mode — same as a stream that survived the upstream
            // feasibility filter only because the client's own profile
            // claims some support for it.
            stream.delivery_method = Some(api::SubtitleDeliveryMethod::Encode);
        }
        // Otherwise: nothing we can do — extraction isn't feasible and it's
        // either a text subtitle (no burn-in path) or subtitle_mode is
        // Strip. Should be rare in practice: the upstream feasibility filter
        // (api/playback.rs, before resolve_default_streams) already drops a
        // stream in this state unless the client's own profile explicitly
        // claims some support for it — that one survives here with no
        // delivery method rather than an External URL that would just fail
        // when fetched.
    }

    // Container attachments (MKV fonts for ASS/SSA): jellyfin-web loads every
    // font one into its libass renderer. They're read from the source like an
    // embedded subtitle, so they're only offered when that's allowed —
    // otherwise drop them rather than advertise URLs that would 404. Always
    // sent as a list, like Jellyfin.
    let attachments = source
        .media_attachments
        .get_or_insert_default();
    if allow_extraction {
        for attachment in attachments.iter_mut() {
            let index = attachment.index;
            attachment.delivery_url = Some(format!(
                "/Videos/{item_id}/{source_id}/Attachments/{index}?ApiKey={access_token}",
            ));
        }
    } else {
        attachments.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remux_sdks::remux::VideoContainer;

    /// A source with no video stream routes to its own transcode branch, which
    /// builds its own URL. That URL is what the client fetches next, so it has
    /// to carry the real session token rather than the `Secret`'s redaction.
    #[test]
    fn audio_only_transcode_url_carries_the_real_token() {
        let session = db::auth::AuthSession {
            device: db::auth::Device {
                access_token: "real-token"
                    .to_string()
                    .into(),
                ..Default::default()
            },
            user: db::User::default(),
        };
        let source = api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![api::MediaStream {
                codec: Some("flac".to_string()),
                type_: api::MediaStreamType::Audio,
                index: 0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let cfg = PlaybackConfig {
            encoding_cfg: EncodingOptions::default(),
            device_profile: None,
            max_bitrate: None,
            play_session_id: "play-session".to_string(),
            item_id: Uuid::new_v4(),
            subtitle_mode: EmbeddedSubtitleHandling::default(),
            is_live: false,
        };
        // Direct play off is what forces the decision down a transcode branch.
        let q = api::PlaybackInfoQuery {
            enable_direct_play: Some(false),
            ..Default::default()
        };

        let decision = build_transcode_decision(
            &source,
            &api::TranscodeReasons::default(),
            None,
            &q,
            &session,
            &cfg,
            true,
        );

        let TranscodeDecision::Transcode(outcome) = decision else {
            panic!("a source with no video stream should transcode");
        };
        assert!(
            outcome
                .url
                .contains("ApiKey=real-token"),
            "audio transcode URL should carry the session token: {}",
            outcome.url
        );
    }

    fn make_video_source(container: VideoContainer) -> api::MediaSourceInfo {
        api::MediaSourceInfo {
            id: Uuid::new_v4(),
            container: Some(container),
            media_streams: vec![
                api::MediaStream {
                    codec: Some("h264".to_string()),
                    type_: api::MediaStreamType::Video,
                    index: 0,
                    ..Default::default()
                },
                api::MediaStream {
                    codec: Some("aac".to_string()),
                    type_: api::MediaStreamType::Audio,
                    index: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn make_session_with_policy(
        policy: remux_sdks::remux::UserPolicy,
    ) -> db::auth::AuthSession {
        db::auth::AuthSession {
            device: db::auth::Device {
                access_token: "tok"
                    .to_string()
                    .into(),
                ..Default::default()
            },
            user: db::User {
                policy: Some(sqlx::types::Json(policy)),
                ..Default::default()
            },
        }
    }

    fn base_cfg(encoding_cfg: EncodingOptions) -> PlaybackConfig {
        PlaybackConfig {
            encoding_cfg,
            device_profile: None,
            max_bitrate: None,
            play_session_id: "s".to_string(),
            item_id: Uuid::new_v4(),
            subtitle_mode: EmbeddedSubtitleHandling::default(),
            is_live: false,
        }
    }

    fn force_transcode_query() -> api::PlaybackInfoQuery {
        api::PlaybackInfoQuery {
            enable_direct_play: Some(false),
            ..Default::default()
        }
    }

    #[test]
    fn forbid_names_the_turned_off_step_a_source_needs() {
        use remux_sdks::remux::{TranscodeReason, TranscodeReasons};
        let reasons = |list: &[TranscodeReason]| {
            let mut reasons = TranscodeReasons::default();
            for reason in list {
                reasons.insert(reason.clone());
            }
            reasons
        };
        let container = TranscodeReason::ContainerNotSupported("mkv".to_string());
        let audio = TranscodeReason::AudioCodecNotSupported("truehd".to_string());
        let video = TranscodeReason::VideoCodecNotSupported("vc1".to_string());
        let burn_in = TranscodeReason::SubtitleCodecNotSupported("pgssub".to_string());
        let all = PlaybackPermissions::default();
        let none = PlaybackPermissions {
            remuxing: false,
            video_transcoding: false,
            audio_transcoding: false,
        };

        assert!(!none.forbid(&reasons(&[])), "direct play needs nothing");
        assert!(
            !none.forbid(&reasons(&[burn_in.clone()])),
            "the subtitle is left out"
        );
        for list in [
            vec![container.clone()],
            vec![audio.clone()],
            vec![video.clone()],
            vec![TranscodeReason::ContainerBitrateExceedsLimit],
        ] {
            assert!(!all.forbid(&reasons(&list)));
            assert!(none.forbid(&reasons(&list)));
        }
        let no_remuxing = PlaybackPermissions {
            remuxing: false,
            ..all
        };
        assert!(no_remuxing.forbid(&reasons(&[container.clone(), burn_in])));
        assert!(
            !no_remuxing.forbid(&reasons(&[container.clone(), audio.clone()])),
            "converting the audio rewrites the container anyway"
        );
        let no_audio = PlaybackPermissions {
            audio_transcoding: false,
            ..all
        };
        assert!(no_audio.forbid(&reasons(&[container.clone(), audio])));
        assert!(!no_audio.forbid(&reasons(&[container.clone(), video.clone()])));
        let no_video = PlaybackPermissions {
            video_transcoding: false,
            ..all
        };
        assert!(no_video.forbid(&reasons(&[container, video])));
    }

    #[test]
    fn remuxing_disabled_by_policy_returns_direct_play() {
        let mut policy = remux_sdks::remux::UserPolicy::default();
        policy.enable_playback_remuxing = false;
        let session = make_session_with_policy(policy);
        let source = make_video_source(VideoContainer::Mkv);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::ContainerNotSupported(
            "mkv".to_string(),
        ));
        let decision = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        );
        assert!(
            matches!(decision, TranscodeDecision::DirectPlay),
            "a forbidden pure remux should fall back to direct play"
        );
    }

    #[test]
    fn remuxing_disabled_globally_returns_direct_play() {
        let session = db::auth::AuthSession {
            device: db::auth::Device {
                access_token: "tok"
                    .to_string()
                    .into(),
                ..Default::default()
            },
            user: db::User::default(),
        };
        let source = make_video_source(VideoContainer::Mkv);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::ContainerNotSupported(
            "mkv".to_string(),
        ));
        let mut enc = EncodingOptions::default();
        enc.enable_remuxing = Some(false);
        let decision = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(enc),
            true,
        );
        assert!(
            matches!(decision, TranscodeDecision::DirectPlay),
            "a globally forbidden pure remux should fall back to direct play"
        );
    }

    #[test]
    fn remuxing_disabled_does_not_block_a_real_video_transcode() {
        let mut policy = remux_sdks::remux::UserPolicy::default();
        policy.enable_playback_remuxing = false;
        let session = make_session_with_policy(policy);
        let source = make_video_source(VideoContainer::Mkv);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::VideoCodecNotSupported(
            "hevc".to_string(),
        ));

        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        ) else {
            panic!("video transcoding remains allowed when only remuxing is disabled");
        };
        assert!(
            outcome
                .url
                .contains("VideoCodec=h264"),
            "{}",
            outcome.url
        );
    }

    #[test]
    fn all_processing_disabled_resolves_requested_codecs_to_copy() {
        let mut policy = remux_sdks::remux::UserPolicy::default();
        policy.enable_playback_remuxing = false;
        policy.enable_video_playback_transcoding = false;
        policy.enable_audio_playback_transcoding = false;
        let session = make_session_with_policy(policy);
        let permissions = PlaybackPermissions::for_user(
            &EncodingOptions::default(),
            Some(&session.user),
        );

        let codecs = permissions.resolve_codecs("h264", "aac", false, false);

        assert_eq!(codecs.video, CodecTarget::from("copy"));
        assert_eq!(codecs.audio, CodecTarget::from("copy"));
        assert!(codecs.direct_play_only);
        assert!(!permissions.processing_available());
    }

    #[test]
    fn same_codec_audio_without_reshaping_is_a_remux_when_remuxing_is_off() {
        let permissions = PlaybackPermissions {
            remuxing: false,
            video_transcoding: true,
            audio_transcoding: true,
        };
        let passthrough = audio_is_passthrough(
            "aac",
            Some("AAC"),
            Some(2),
            Some(192_000),
            None,
            None,
        );
        assert!(passthrough);
        let codecs = permissions.resolve_codecs("copy", "aac", passthrough, false);
        assert!(codecs.direct_play_only);
        assert_eq!(codecs.audio, CodecTarget::from("aac"));

        let downmix =
            audio_is_passthrough("aac", Some("aac"), Some(6), None, Some(2), None);
        assert!(!downmix);
        assert!(
            !permissions
                .resolve_codecs("copy", "aac", downmix, false)
                .direct_play_only
        );
        assert!(!audio_is_passthrough(
            "aac",
            Some("ac3"),
            None,
            None,
            None,
            None
        ));
        assert!(!audio_is_passthrough("aac", None, None, None, None, None));
        assert!(!audio_is_passthrough(
            "aac",
            Some("aac"),
            Some(2),
            None,
            None,
            Some(128_000)
        ));
    }

    #[test]
    fn selected_audio_stream_follows_the_requested_index() {
        let audio = |index, codec: &str| api::MediaStream {
            type_: api::MediaStreamType::Audio,
            index,
            codec: Some(codec.to_string()),
            ..Default::default()
        };
        let source = api::MediaSourceInfo {
            media_streams: vec![audio(1, "truehd"), audio(2, "ac3")],
            ..Default::default()
        };
        let codec = |idx| {
            selected_audio_stream(&source, idx).and_then(|s| {
                s.codec
                    .as_deref()
            })
        };
        assert_eq!(codec(None), Some("truehd"));
        assert_eq!(codec(Some(2)), Some("ac3"));
        assert_eq!(codec(Some(9)), Some("truehd"));
    }

    #[test]
    fn subtitle_burn_respects_global_and_user_video_transcoding_permissions() {
        let mut encoding = EncodingOptions::default();
        encoding.enable_video_transcoding = Some(false);
        let globally_disabled = PlaybackPermissions::for_user(&encoding, None);

        let mut policy = remux_sdks::remux::UserPolicy::default();
        policy.enable_video_playback_transcoding = false;
        let session = make_session_with_policy(policy);
        let user_disabled = PlaybackPermissions::for_user(
            &EncodingOptions::default(),
            Some(&session.user),
        );

        for permissions in [globally_disabled, user_disabled] {
            let codecs = permissions.resolve_codecs("copy", "copy", false, true);
            assert_eq!(codecs.video, CodecTarget::from("copy"));
            assert!(!codecs.burn_subtitle);
        }

        let allowed = PlaybackPermissions::for_user(&EncodingOptions::default(), None)
            .resolve_codecs("copy", "copy", false, true);
        assert_eq!(allowed.video, CodecTarget::from("h264"));
        assert!(allowed.burn_subtitle);
    }

    #[test]
    fn client_direct_stream_report_is_kept_as_reported() {
        let permissions = PlaybackPermissions {
            remuxing: false,
            video_transcoding: true,
            audio_transcoding: true,
        };

        assert_eq!(
            permissions.constrain_reported_method(PlayMethod::DirectStream),
            PlayMethod::DirectStream
        );
        assert_eq!(
            permissions.constrain_reported_method(PlayMethod::Transcode),
            PlayMethod::Transcode
        );
    }

    #[test]
    fn client_transcode_report_is_constrained_when_no_processing_is_allowed() {
        let permissions = PlaybackPermissions {
            remuxing: false,
            video_transcoding: false,
            audio_transcoding: false,
        };

        assert_eq!(
            permissions.constrain_reported_method(PlayMethod::Transcode),
            PlayMethod::DirectPlay
        );
    }

    #[test]
    fn audio_transcode_disabled_by_policy_forces_copy() {
        let mut policy = remux_sdks::remux::UserPolicy::default();
        policy.enable_audio_playback_transcoding = false;
        let session = make_session_with_policy(policy);
        let source = make_video_source(VideoContainer::Ts);
        // Both video AND audio need transcoding so the result is a real transcode
        // URL (video=h264). The audio codec must be copy despite needing a transcode.
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::VideoCodecNotSupported(
            "hevc".to_string(),
        ));
        reasons.insert(api::TranscodeReason::AudioCodecNotSupported(
            "ac3".to_string(),
        ));
        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        ) else {
            panic!("expected transcode outcome");
        };
        assert!(
            outcome
                .url
                .contains("AudioCodec=copy"),
            "audio codec should be copy when transcoding is disabled: {}",
            outcome.url
        );
    }

    #[test]
    fn audio_transcode_disabled_globally_forces_copy() {
        let session = db::auth::AuthSession {
            device: db::auth::Device {
                access_token: "tok"
                    .to_string()
                    .into(),
                ..Default::default()
            },
            user: db::User::default(),
        };
        let source = make_video_source(VideoContainer::Ts);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::VideoCodecNotSupported(
            "hevc".to_string(),
        ));
        reasons.insert(api::TranscodeReason::AudioCodecNotSupported(
            "ac3".to_string(),
        ));
        let mut enc = EncodingOptions::default();
        enc.enable_audio_transcoding = Some(false);
        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(enc),
            true,
        ) else {
            panic!("expected transcode outcome");
        };
        assert!(
            outcome
                .url
                .contains("AudioCodec=copy"),
            "global audio transcoding disabled should force copy: {}",
            outcome.url
        );
    }

    #[test]
    fn both_copy_same_container_returns_direct_play() {
        // video transcode disabled + audio doesn't need transcoding + container matches
        // → nothing would change → direct play
        let mut policy = remux_sdks::remux::UserPolicy::default();
        policy.enable_video_playback_transcoding = false;
        let session = make_session_with_policy(policy);
        let source = make_video_source(VideoContainer::Ts);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::VideoCodecNotSupported(
            "hevc".to_string(),
        ));
        // No audio transcode reason — audio codec would be copy already.
        // With video also forced to copy and same container (ts) the result is a no-op.
        let decision = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        );
        assert!(
            matches!(decision, TranscodeDecision::DirectPlay),
            "no-op remux should be upgraded to direct play"
        );
    }

    #[test]
    fn hevc_tag_mismatch_same_container_still_remuxes() {
        // Rewriting hvc1/hev1 is the sole purpose of this remux. Returning
        // direct play merely because the container already matches would leave
        // the incompatible sample entry untouched.
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Ts);
        source.media_streams[0].codec = Some("hevc".to_string());
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::VideoCodecTagNotSupported(
            "hev1".to_string(),
        ));

        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        ) else {
            panic!("an HEVC sample-entry mismatch must remux, not direct play");
        };
        assert!(
            outcome
                .url
                .contains("VideoCodec=copy")
        );
    }

    /// An HEVC stream copy out of MKV, so the target container differs and the
    /// decision reaches the URL builder.
    fn hevc_copy_outcome(
        codec: &str,
        codec_tag: Option<&str>,
    ) -> super::TranscodeOutcome {
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Mkv);
        source.media_streams[0].codec = Some(codec.to_string());
        source.media_streams[0].codec_tag = codec_tag.map(str::to_string);
        let mut q = force_transcode_query();
        q.device_profile = Some(api::DeviceProfile::default());

        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &api::TranscodeReasons::default(),
            None,
            &q,
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        ) else {
            panic!("expected a remux");
        };
        outcome
    }

    #[test]
    fn requested_channel_cap_is_carried_on_the_transcoding_url() {
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let source = make_video_source(VideoContainer::Mkv);
        let mut q = force_transcode_query();
        q.device_profile = Some(api::DeviceProfile::default());
        q.max_audio_channels = Some(2);
        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &api::TranscodeReasons::default(),
            None,
            &q,
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        ) else {
            panic!("expected a transcode");
        };
        assert!(
            outcome
                .url
                .contains("&TranscodingMaxAudioChannels=2"),
            "{}",
            outcome.url
        );
    }

    #[test]
    fn hevc_copy_url_carries_the_resolved_sample_entry_tag() {
        let url = hevc_copy_outcome("hevc", Some("hev1")).url;
        assert!(url.contains("&VideoCodecTag=hev1"), "{url}");
    }

    #[test]
    fn hevc_copy_url_keeps_hvc1_for_an_ordinary_source() {
        let url = hevc_copy_outcome("hevc", Some("hvc1")).url;
        assert!(url.contains("&VideoCodecTag=hvc1"), "{url}");
    }

    #[test]
    fn non_hevc_copy_url_omits_the_sample_entry_tag() {
        // Only HEVC has a sample entry to rewrite; on anything else the
        // parameter is noise the session would carry around for nothing.
        let url = hevc_copy_outcome("h264", Some("avc1")).url;
        assert!(!url.contains("VideoCodecTag"), "{url}");
    }

    #[test]
    fn both_copy_different_container_returns_transcode() {
        // video transcode disabled + audio copy + but container needs to change → remux URL
        let mut policy = remux_sdks::remux::UserPolicy::default();
        policy.enable_video_playback_transcoding = false;
        let session = make_session_with_policy(policy);
        // Source is mkv, transcoding profile will pick ts → remux is needed
        let source = make_video_source(VideoContainer::Mkv);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::VideoCodecNotSupported(
            "hevc".to_string(),
        ));
        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        ) else {
            panic!("expected transcode outcome for container remux");
        };
        assert_eq!(outcome.container, "ts");
    }

    fn dts_outcome(transcode_audio: Vec<remux_sdks::remux::AudioCodec>) -> String {
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Mkv);
        source.media_streams[1].codec = Some("dts".to_string());
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::ContainerNotSupported(
            "source=mkv".to_string(),
        ));
        let cfg = PlaybackConfig {
            device_profile: Some(api::DeviceProfile {
                transcoding_profiles: vec![remux_sdks::remux::TranscodingProfile {
                    container: Some(VideoContainer::Mp4),
                    protocol: Some(TranscodingProtocol::Hls),
                    type_: Some(DlnaProfileType::Video),
                    audio_codec: Some(transcode_audio),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..base_cfg(EncodingOptions::default())
        };
        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &cfg,
            true,
        ) else {
            panic!("an mkv the client cannot play must be transcoded");
        };
        outcome.url
    }

    #[test]
    fn audio_the_transcoding_profile_does_not_list_is_converted() {
        use remux_sdks::remux::AudioCodec;
        let url = dts_outcome(vec![
            AudioCodec::Aac,
            AudioCodec::Mp3,
            AudioCodec::Ac3,
            AudioCodec::Eac3,
        ]);
        assert!(url.contains("AudioCodec=aac"), "{url}");
        assert!(url.contains("AudioCodecNotSupported"), "{url}");
    }

    #[test]
    fn audio_the_transcoding_profile_lists_is_copied() {
        use remux_sdks::remux::AudioCodec;
        let url = dts_outcome(vec![AudioCodec::Aac, AudioCodec::Dts]);
        assert!(url.contains("AudioCodec=copy"), "{url}");
        let url = dts_outcome(vec![]);
        assert!(url.contains("AudioCodec=copy"), "{url}");
    }

    #[test]
    fn video_profile_not_supported_forces_a_real_video_transcode() {
        // Detecting the reason is not enough — build_video_transcode must also
        // act on it, or a device-profile rejection (e.g. Hi10p) would still
        // direct-play as VideoCodec=copy despite being reported as unsupported.
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let source = make_video_source(VideoContainer::Mkv);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::VideoProfileNotSupported(
            "High 10".to_string(),
        ));
        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &base_cfg(EncodingOptions::default()),
            true,
        ) else {
            panic!(
                "VideoProfileNotSupported must trigger a transcode, not direct play"
            );
        };
        assert!(
            outcome
                .url
                .contains("VideoCodec=h264"),
            "VideoProfileNotSupported must force real video re-encoding, not copy: {}",
            outcome.url
        );
    }

    fn size_limited_outcome(
        limit_codec: Option<&str>,
        reason: api::TranscodeReason,
    ) -> String {
        use remux_sdks::remux::{
            CodecProfile, CodecProfileType, ProfileCondition, ProfileConditionProperty,
            ProfileConditionType,
        };
        let at_most = |property, value: &str| ProfileCondition {
            condition: Some(ProfileConditionType::LessThanEqual),
            property: Some(property),
            value: Some(value.to_string()),
            is_required: Some(false),
        };
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Mkv);
        source.media_streams[0].codec = Some("hevc".to_string());
        source.media_streams[0].width = Some(3840);
        source.media_streams[0].height = Some(2160);
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(reason);
        let cfg = PlaybackConfig {
            device_profile: Some(api::DeviceProfile {
                transcoding_profiles: vec![remux_sdks::remux::TranscodingProfile {
                    container: Some(VideoContainer::Ts),
                    protocol: Some(TranscodingProtocol::Hls),
                    type_: Some(DlnaProfileType::Video),
                    ..Default::default()
                }],
                codec_profiles: vec![CodecProfile {
                    type_: Some(CodecProfileType::Video),
                    codec: limit_codec.map(|c| vec![c.to_string()]),
                    conditions: vec![
                        at_most(ProfileConditionProperty::Width, "1920"),
                        at_most(ProfileConditionProperty::Height, "1080"),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..base_cfg(EncodingOptions::default())
        };
        let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
            &source,
            &reasons,
            None,
            &force_transcode_query(),
            &session,
            &cfg,
            true,
        ) else {
            panic!("a source the client cannot play must be transcoded");
        };
        outcome.url
    }

    #[test]
    fn a_video_transcode_is_sized_to_the_profiles_width_and_height() {
        // A 1080p screen that can't decode 4K: the re-encode has to come out
        // at 1080p, or the client can't play it either.
        let url = size_limited_outcome(
            None,
            api::TranscodeReason::VideoResolutionNotSupported("3840".to_string()),
        );
        assert!(url.contains("VideoCodec=h264"), "{url}");
        assert!(url.contains("&MaxWidth=1920&MaxHeight=1080"), "{url}");
    }

    #[test]
    fn the_size_limit_follows_the_codec_it_is_declared_for() {
        let url = size_limited_outcome(
            Some("h264"),
            api::TranscodeReason::VideoResolutionNotSupported("3840".to_string()),
        );
        assert!(url.contains("&MaxWidth=1920&MaxHeight=1080"), "{url}");

        // A limit on HEVC alone says nothing about the H.264 the transcode makes.
        let url = size_limited_outcome(
            Some("hevc"),
            api::TranscodeReason::VideoResolutionNotSupported("3840".to_string()),
        );
        assert!(url.contains("VideoCodec=h264"), "{url}");
        assert!(!url.contains("MaxWidth"), "{url}");
        assert!(!url.contains("MaxHeight"), "{url}");
    }

    #[test]
    fn a_video_copy_carries_no_size_limit() {
        // Only the audio is converted; the video is copied at its own size.
        let url = size_limited_outcome(
            None,
            api::TranscodeReason::AudioCodecNotSupported("dts".to_string()),
        );
        assert!(url.contains("VideoCodec=copy"), "{url}");
        assert!(!url.contains("MaxWidth"), "{url}");
        assert!(!url.contains("MaxHeight"), "{url}");
    }

    #[test]
    fn burn_in_url_follows_extraction_feasibility_for_external_only_pgs() {
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Mkv);
        let stream = |codec: &str, type_, index| api::MediaStream {
            codec: Some(codec.to_string()),
            type_,
            index,
            ..Default::default()
        };
        source.media_streams = vec![
            stream("h264", api::MediaStreamType::Video, 0),
            stream("aac", api::MediaStreamType::Audio, 1),
            stream("hdmv_pgs_subtitle", api::MediaStreamType::Subtitle, 2),
        ];
        let mut cfg = base_cfg(EncodingOptions::default());
        cfg.device_profile = Some(api::DeviceProfile {
            subtitle_profiles: vec![remux_sdks::remux::SubtitleProfile {
                format: Some("pgs".to_string()),
                method: Some(remux_sdks::remux::SubtitleDeliveryMethod::External),
            }],
            ..Default::default()
        });
        cfg.subtitle_mode = EmbeddedSubtitleHandling::Burn;
        let mut reasons = api::TranscodeReasons::default();
        reasons.insert(api::TranscodeReason::SubtitleCodecNotSupported(
            "hdmv_pgs_subtitle".to_string(),
        ));
        let url = |allow_extraction| {
            let TranscodeDecision::Transcode(outcome) = build_transcode_decision(
                &source,
                &reasons,
                Some(2),
                &api::PlaybackInfoQuery::default(),
                &session,
                &cfg,
                allow_extraction,
            ) else {
                panic!("expected a transcode");
            };
            outcome.url
        };

        assert!(url(false).contains("SubtitleMethod=Encode"));
        assert!(!url(true).contains("SubtitleMethod=Encode"));
    }

    #[test]
    fn test_burn_mode_transcodes_only_when_subtitle_actively_selected() {
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Mkv);
        source.media_streams = vec![
            api::MediaStream {
                codec: Some("h264".to_string()),
                type_: api::MediaStreamType::Video,
                index: 0,
                ..Default::default()
            },
            api::MediaStream {
                codec: Some("aac".to_string()),
                type_: api::MediaStreamType::Audio,
                index: 1,
                ..Default::default()
            },
            api::MediaStream {
                codec: Some("hdmv_pgs_subtitle".to_string()),
                type_: api::MediaStreamType::Subtitle,
                index: 2,
                ..Default::default()
            },
        ];

        let profile = api::DeviceProfile {
            direct_play_profiles: vec![remux_sdks::remux::DirectPlayProfile {
                container: Some(vec![remux_sdks::remux::VideoContainer::Mkv]),
                video_codec: Some(vec![remux_sdks::remux::VideoCodec::H264]),
                audio_codec: Some(vec![remux_sdks::remux::AudioCodec::Aac]),
                type_: Some(remux_sdks::remux::DlnaProfileType::Video),
            }],
            subtitle_profiles: vec![remux_sdks::remux::SubtitleProfile {
                format: Some("vtt".to_string()),
                method: Some(remux_sdks::remux::SubtitleDeliveryMethod::External),
            }],
            ..Default::default()
        };

        let mut cfg = base_cfg(EncodingOptions::default());
        cfg.device_profile = Some(profile);
        cfg.subtitle_mode = EmbeddedSubtitleHandling::Burn;

        // When NO subtitle is selected (None): DirectPlay (no transcode reasons)
        let reasons = api::TranscodeReasons::default();
        let query = api::PlaybackInfoQuery::default();
        let decision = build_transcode_decision(
            &source, &reasons, None, &query, &session, &cfg, true,
        );
        assert!(
            matches!(decision, TranscodeDecision::DirectPlay),
            "no subtitle selected in burn mode should remain direct play"
        );

        // When PGS subtitle (index 2) is actively selected: Transcode with video re-encoding
        let mut burn_reasons = api::TranscodeReasons::default();
        burn_reasons.insert(api::TranscodeReason::SubtitleCodecNotSupported(
            "hdmv_pgs_subtitle".to_string(),
        ));
        let decision_sub = build_transcode_decision(
            &source,
            &burn_reasons,
            Some(2),
            &query,
            &session,
            &cfg,
            true,
        );
        match decision_sub {
            TranscodeDecision::Transcode(outcome) => {
                assert!(
                    outcome
                        .url
                        .contains("VideoCodec=h264"),
                    "PGS burn-in must trigger video transcoding: {}",
                    outcome.url
                );
                assert!(
                    outcome
                        .url
                        .contains("SubtitleMethod=Encode"),
                    "PGS burn-in must set SubtitleMethod=Encode: {}",
                    outcome.url
                );
            }
            TranscodeDecision::DirectPlay => {
                panic!("PGS subtitle selected in burn mode must trigger transcoding");
            }
        }
    }

    #[test]
    fn a_subtitle_rendition_prefers_the_hls_video_profile_over_the_client_order() {
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Mkv);
        source
            .media_streams
            .push(api::MediaStream {
                codec: Some("subrip".to_string()),
                type_: api::MediaStreamType::Subtitle,
                is_text_subtitle_stream: true,
                index: 2,
                ..Default::default()
            });
        let transcoding = |protocol, container| remux_sdks::remux::TranscodingProfile {
            type_: Some(remux_sdks::remux::DlnaProfileType::Video),
            protocol: Some(protocol),
            container: Some(container),
            ..Default::default()
        };
        let profile = api::DeviceProfile {
            subtitle_profiles: vec![remux_sdks::remux::SubtitleProfile {
                format: Some("vtt".to_string()),
                method: Some(remux_sdks::remux::SubtitleDeliveryMethod::Hls),
            }],
            // The client lists progressive HTTP first: without the rendition
            // exception this picks a /stream URL, which has no master to
            // carry the rendition.
            transcoding_profiles: vec![
                transcoding(
                    remux_sdks::remux::TranscodingProtocol::Http,
                    VideoContainer::Mp4,
                ),
                transcoding(
                    remux_sdks::remux::TranscodingProtocol::Hls,
                    VideoContainer::Ts,
                ),
            ],
            ..Default::default()
        };
        let mut cfg = base_cfg(EncodingOptions::default());
        cfg.device_profile = Some(profile);
        let query = api::PlaybackInfoQuery {
            subtitle_method: Some(remux_sdks::remux::SubtitleDeliveryMethod::Hls),
            // The rendition shapes a transcode; it does not by itself turn a
            // direct-playable source into one (as in Jellyfin).
            enable_direct_play: Some(false),
            ..Default::default()
        };
        let decision = build_transcode_decision(
            &source,
            &api::TranscodeReasons::default(),
            Some(2),
            &query,
            &session,
            &cfg,
            true,
        );
        match decision {
            TranscodeDecision::Transcode(outcome) => {
                assert!(
                    outcome
                        .url
                        .contains("/master.m3u8"),
                    "an HLS subtitle rendition needs the HLS master: {}",
                    outcome.url
                );
                assert!(
                    outcome
                        .url
                        .contains("SubtitleMethod=Hls"),
                    "an HLS rendition must be requested on the master: {}",
                    outcome.url
                );
            }
            TranscodeDecision::DirectPlay => {
                panic!("an HLS subtitle rendition must not stay direct play");
            }
        }
    }

    #[test]
    fn a_subtitle_rendition_without_an_hls_profile_stays_progressive() {
        // HTTP-only profile: no master exists, so the Hls request is dropped
        // rather than promising a rendition on a /stream URL.
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let mut source = make_video_source(VideoContainer::Mkv);
        source
            .media_streams
            .push(api::MediaStream {
                codec: Some("subrip".to_string()),
                type_: api::MediaStreamType::Subtitle,
                is_text_subtitle_stream: true,
                index: 2,
                ..Default::default()
            });
        let profile = api::DeviceProfile {
            subtitle_profiles: vec![remux_sdks::remux::SubtitleProfile {
                format: Some("vtt".to_string()),
                method: Some(remux_sdks::remux::SubtitleDeliveryMethod::Hls),
            }],
            transcoding_profiles: vec![remux_sdks::remux::TranscodingProfile {
                type_: Some(remux_sdks::remux::DlnaProfileType::Video),
                protocol: Some(remux_sdks::remux::TranscodingProtocol::Http),
                container: Some(VideoContainer::Mp4),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut cfg = base_cfg(EncodingOptions::default());
        cfg.device_profile = Some(profile);
        let query = api::PlaybackInfoQuery {
            subtitle_method: Some(remux_sdks::remux::SubtitleDeliveryMethod::Hls),
            enable_direct_play: Some(false),
            ..Default::default()
        };
        let decision = build_transcode_decision(
            &source,
            &api::TranscodeReasons::default(),
            Some(2),
            &query,
            &session,
            &cfg,
            true,
        );
        match decision {
            TranscodeDecision::Transcode(outcome) => {
                assert!(
                    outcome
                        .url
                        .contains("/stream.mp4"),
                    "the progressive URL stays: {}",
                    outcome.url
                );
                assert!(
                    !outcome
                        .url
                        .contains("SubtitleMethod="),
                    "the Hls request is dropped, not turned into a burn: {}",
                    outcome.url
                );
            }
            TranscodeDecision::DirectPlay => {
                panic!("a forced transcode must not stay direct play");
            }
        }
    }

    #[test]
    fn the_direct_play_shortcut_keeps_a_negotiated_rendition() {
        let session =
            make_session_with_policy(remux_sdks::remux::UserPolicy::default());
        let video = |protocol, container| remux_sdks::remux::TranscodingProfile {
            type_: Some(remux_sdks::remux::DlnaProfileType::Video),
            protocol: Some(protocol),
            container: Some(container),
            ..Default::default()
        };
        let profile = |transcoding| api::DeviceProfile {
            subtitle_profiles: vec![remux_sdks::remux::SubtitleProfile {
                format: Some("vtt".to_string()),
                method: Some(remux_sdks::remux::SubtitleDeliveryMethod::Hls),
            }],
            transcoding_profiles: transcoding,
            ..Default::default()
        };
        let source = |container| {
            let mut source = make_video_source(container);
            source
                .media_streams
                .push(api::MediaStream {
                    codec: Some("subrip".to_string()),
                    type_: api::MediaStreamType::Subtitle,
                    is_text_subtitle_stream: true,
                    index: 2,
                    ..Default::default()
                });
            source
        };
        let query = api::PlaybackInfoQuery {
            subtitle_method: Some(remux_sdks::remux::SubtitleDeliveryMethod::Hls),
            enable_direct_play: Some(false),
            ..Default::default()
        };
        let mut cfg = base_cfg(EncodingOptions::default());
        cfg.device_profile = Some(profile(vec![video(
            remux_sdks::remux::TranscodingProtocol::Hls,
            VideoContainer::Ts,
        )]));
        // A TS source already in the HLS/TS target container: the shortcut
        // must not hand it over as a file and drop the rendition.
        let decision = build_transcode_decision(
            &source(VideoContainer::Ts),
            &api::TranscodeReasons::default(),
            Some(2),
            &query,
            &session,
            &cfg,
            true,
        );
        match decision {
            TranscodeDecision::Transcode(outcome) => {
                assert!(
                    outcome
                        .url
                        .contains("/master.m3u8"),
                    "{}",
                    outcome.url
                );
                assert!(
                    outcome
                        .url
                        .contains("SubtitleMethod=Hls"),
                    "{}",
                    outcome.url
                );
            }
            TranscodeDecision::DirectPlay => {
                panic!("the shortcut must not drop a negotiated rendition");
            }
        }
        // Without an HLS profile the Hls request is dropped, so the same
        // shortcut is still allowed for an MP4 source on an HTTP profile.
        let mut cfg = base_cfg(EncodingOptions::default());
        cfg.device_profile = Some(profile(vec![video(
            remux_sdks::remux::TranscodingProtocol::Http,
            VideoContainer::Mp4,
        )]));
        let decision = build_transcode_decision(
            &source(VideoContainer::Mp4),
            &api::TranscodeReasons::default(),
            Some(2),
            &query,
            &session,
            &cfg,
            true,
        );
        assert!(
            matches!(decision, TranscodeDecision::DirectPlay),
            "a dropped rendition leaves the no-op remux shortcut in place"
        );
    }

    fn make_subtitle_source(
        text_codec: &str,
        image_codec: &str,
    ) -> api::MediaSourceInfo {
        api::MediaSourceInfo {
            id: Uuid::new_v4(),
            media_streams: vec![
                api::MediaStream {
                    codec: Some(text_codec.to_string()),
                    type_: api::MediaStreamType::Subtitle,
                    is_text_subtitle_stream: true,
                    index: 0,
                    ..Default::default()
                },
                api::MediaStream {
                    codec: Some(image_codec.to_string()),
                    type_: api::MediaStreamType::Subtitle,
                    is_text_subtitle_stream: false,
                    index: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn extraction_feasible_offers_external_delivery_for_text_and_pgs_capable_image_subs()
     {
        // local source, or remote with the setting on: allow_extraction = true.
        // Both text and image subtitles should be offered as External, backed
        // by extraction, regardless of subtitle_mode — but only once the
        // client's profile actually declares it can consume the image
        // format externally (raw PGS; there's no OCR/text conversion for it).
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        let profile = api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("pgs".to_string()),
                method: Some(api::SubtitleDeliveryMethod::External),
            }],
            ..Default::default()
        };
        apply_subtitle_delivery(
            &mut source,
            Uuid::new_v4(),
            "tok",
            &Some(profile),
            EmbeddedSubtitleHandling::Burn,
            true,
            false,
        );
        for stream in &source.media_streams {
            assert_eq!(
                stream.delivery_method,
                Some(api::SubtitleDeliveryMethod::External),
                "stream {:?} should be delivered externally when extraction is feasible \
                 and the client's profile can consume it",
                stream.codec
            );
        }
    }

    #[test]
    fn subtitle_hls_method_gates_on_extraction_live_and_image() {
        let profile = Some(api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("vtt".to_string()),
                method: Some(api::SubtitleDeliveryMethod::Hls),
            }],
            ..Default::default()
        });
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        // Embedded text, extraction allowed → Hls.
        assert_eq!(
            subtitle_hls_method(&source, Some(0), &profile, false, true, false),
            Some(api::SubtitleDeliveryMethod::Hls)
        );
        // Embedded text, extraction gated off → nothing (the session
        // could not build the rendition the URL would promise).
        assert_eq!(
            subtitle_hls_method(&source, Some(0), &profile, false, false, false),
            None
        );
        // Image track selected → nothing.
        assert_eq!(
            subtitle_hls_method(&source, Some(1), &profile, false, true, false),
            None
        );
        // Live → nothing.
        assert_eq!(
            subtitle_hls_method(&source, Some(0), &profile, true, true, false),
            None
        );
        // Index not in the pre-injection list (an injected add-on
        // external): the profile alone decides.
        assert_eq!(
            subtitle_hls_method(&source, Some(99), &profile, false, true, false),
            Some(api::SubtitleDeliveryMethod::Hls)
        );
        // An explicit Hls request needs no profile declaration: the request
        // itself is Jellyfin's trigger.
        assert_eq!(
            subtitle_hls_method(&source, Some(0), &None, false, true, true),
            Some(api::SubtitleDeliveryMethod::Hls)
        );
        // No profile and no explicit request: nothing asks for Hls.
        assert_eq!(
            subtitle_hls_method(&source, Some(0), &None, false, true, false),
            None
        );
        // -1 is "off", not an unknown track: no rendition.
        assert_eq!(
            subtitle_hls_method(&source, Some(-1), &profile, false, true, false),
            None
        );
        // External image sidecar mislabelled webvtt by codec: the path
        // guard keeps it out even though the found-branch sees text.
        source
            .media_streams
            .push(api::MediaStream {
                codec: Some("webvtt".to_string()),
                type_: api::MediaStreamType::Subtitle,
                is_external: true,
                is_text_subtitle_stream: true,
                index: 2,
                path: Some("subs/movie.sup".to_string()),
                ..Default::default()
            });
        assert_eq!(
            subtitle_hls_method(&source, Some(2), &profile, false, true, false),
            None
        );
    }

    #[test]
    fn hls_profile_advertises_renditions_instead_of_sidecars_on_hls_sources() {
        let profile = api::DeviceProfile {
            subtitle_profiles: vec![api::SubtitleProfile {
                format: Some("vtt".to_string()),
                method: Some(api::SubtitleDeliveryMethod::Hls),
            }],
            ..Default::default()
        };
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        source.transcoding_sub_protocol = "hls".to_string();
        // An image sidecar whose codec mapping says webvtt: the path
        // extension is the only thing that identifies it as an image.
        source
            .media_streams
            .push(api::MediaStream {
                codec: Some("webvtt".to_string()),
                type_: api::MediaStreamType::Subtitle,
                is_external: true,
                is_text_subtitle_stream: true,
                index: 2,
                path: Some("subs/movie.sup".to_string()),
                ..Default::default()
            });
        let profile = Some(profile);
        apply_subtitle_delivery(
            &mut source,
            Uuid::new_v4(),
            "tok",
            &profile,
            EmbeddedSubtitleHandling::Burn,
            true,
            false,
        );
        let text = &source.media_streams[0];
        assert_eq!(
            text.delivery_method,
            Some(api::SubtitleDeliveryMethod::Hls),
            "text track becomes a manifest rendition"
        );
        assert_eq!(text.delivery_url, None, "no sidecar URL alongside Hls");
        let image = &source.media_streams[1];
        assert_eq!(
            image.delivery_method,
            Some(api::SubtitleDeliveryMethod::Encode),
            "image tracks never become renditions"
        );
        let image_sidecar = &source.media_streams[2];
        assert_eq!(
            image_sidecar.delivery_method,
            Some(api::SubtitleDeliveryMethod::External),
            "a .sup sidecar mislabelled webvtt keeps sidecar delivery"
        );
    }

    #[test]
    fn embed_profile_wins_over_hls_for_embedded_tracks() {
        // A profile declaring both: embedded tracks keep Embed (the
        // pre-existing precedence); Hls is only the fallback for
        // tracks the profile does not embed.
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        source.transcoding_sub_protocol = "hls".to_string();
        let profile = api::DeviceProfile {
            subtitle_profiles: vec![
                api::SubtitleProfile {
                    format: Some("srt".to_string()),
                    method: Some(api::SubtitleDeliveryMethod::Embed),
                },
                api::SubtitleProfile {
                    format: Some("vtt".to_string()),
                    method: Some(api::SubtitleDeliveryMethod::Hls),
                },
            ],
            ..Default::default()
        };
        apply_subtitle_delivery(
            &mut source,
            Uuid::new_v4(),
            "tok",
            &Some(profile),
            EmbeddedSubtitleHandling::Burn,
            true,
            false,
        );
        assert_eq!(
            source.media_streams[0].delivery_method,
            Some(api::SubtitleDeliveryMethod::Embed)
        );
    }

    #[test]
    fn extraction_feasible_but_client_cant_consume_pgs_falls_back_to_burn() {
        // Regression test: allow_extraction = true but no profile declares
        // PGS support. The image subtitle must NOT be advertised as
        // External — that would produce a .vtt URL the extraction endpoint
        // can't satisfy (no OCR/text conversion for image subtitles) — it
        // should burn in instead when the mode allows it. The text
        // subtitle's extraction never depended on PGS support, so it's
        // unaffected.
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        apply_subtitle_delivery(
            &mut source,
            Uuid::new_v4(),
            "tok",
            &None,
            EmbeddedSubtitleHandling::Burn,
            true,
            false,
        );
        let text = &source.media_streams[0];
        let image = &source.media_streams[1];
        assert_eq!(
            text.delivery_method,
            Some(api::SubtitleDeliveryMethod::External),
            "text subtitle extraction doesn't depend on PGS support"
        );
        assert_eq!(
            image.delivery_method,
            Some(api::SubtitleDeliveryMethod::Encode),
            "image subtitle the client can't consume externally must burn in, \
             not get an unusable vtt URL"
        );
    }

    #[test]
    fn extraction_infeasible_burn_mode_falls_back_to_encode_for_image_only() {
        // remote source, setting off: allow_extraction = false. Burn mode
        // should burn in the image subtitle (Encode) but has no burn-in path
        // for text subtitles, so those get no delivery method at all.
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        apply_subtitle_delivery(
            &mut source,
            Uuid::new_v4(),
            "tok",
            &None,
            EmbeddedSubtitleHandling::Burn,
            false,
            false,
        );
        let text = &source.media_streams[0];
        let image = &source.media_streams[1];
        assert_eq!(
            text.delivery_method, None,
            "text subtitle has no burn-in path and extraction is infeasible"
        );
        assert_eq!(
            image.delivery_method,
            Some(api::SubtitleDeliveryMethod::Encode),
            "image subtitle should burn in when extraction is infeasible"
        );
    }

    #[test]
    fn extraction_infeasible_strip_mode_delivers_neither_stream() {
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        apply_subtitle_delivery(
            &mut source,
            Uuid::new_v4(),
            "tok",
            &None,
            EmbeddedSubtitleHandling::Strip,
            false,
            false,
        );
        for stream in &source.media_streams {
            assert_eq!(
                stream.delivery_method, None,
                "stream {:?} should not be deliverable in strip mode when extraction is infeasible",
                stream.codec
            );
        }
    }

    #[test]
    fn already_external_stream_ignores_extraction_feasibility() {
        // A stream that's already external (e.g. via append_external_subtitles)
        // must keep getting a delivery URL whether or not extraction is
        // feasible — it never needed extraction in the first place.
        let mut source = make_subtitle_source("subrip", "hdmv_pgs_subtitle");
        source.media_streams[0].is_external = true;
        apply_subtitle_delivery(
            &mut source,
            Uuid::new_v4(),
            "real-token",
            &None,
            EmbeddedSubtitleHandling::Strip,
            false,
            false,
        );
        let text = &source.media_streams[0];
        assert_eq!(
            text.delivery_method,
            Some(api::SubtitleDeliveryMethod::External)
        );
        assert!(
            text.delivery_url
                .as_deref()
                .unwrap_or_default()
                .contains("ApiKey=real-token"),
            "external stream should still carry a working delivery URL"
        );
        assert!(
            text.is_external,
            "a subtitle file stays external, as Jellyfin reports it"
        );
    }
}
