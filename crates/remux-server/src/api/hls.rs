use crate::ids::UserId;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_anyhow::ApiResult as Result;
use axum_extra::extract::Query;
use http::{Response, StatusCode};
use remux_macros::get;
use tokio_util::io::ReaderStream;
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

use remux_sdks::remux::{AudioCodec, HardwareAccelerationType};

use crate::{
    AppState, IntoApiError, OptionExt, ResultExt, api, common,
    common::{HideConsole, TickUnit, ToRunTimeTicks},
    db,
    db::auth,
    playback::{
        codec::CodecTarget,
        decision::{PlaybackPermissions, audio_is_passthrough, selected_audio_stream},
        engine::InputTrack,
        hls_upstream::HlsUpstream,
        hw_accel,
        session::{
            SegmentContainer, SubtitleRendition, SubtitleRenditionSource,
            TranscodeSession, TranscodeState,
        },
    },
    playback_session::{FfmpegTrack, ServedPlayback, TRANSCODE_CREATE_LOCKS},
};

enum HlsSessionResult {
    Transcode(Arc<tokio::sync::RwLock<TranscodeSession>>, String),
    /// The request needs processing the server or user policy disallows.
    Forbidden(&'static str),
}

/// Whether `index` names a subtitle stream delivered as an HLS rendition
/// (`SubtitleDeliveryMethod.Hls`). Such a stream is fetched by the player from
/// the manifest, never mapped into ffmpeg, so it can never be burned in.
fn is_hls_subtitle(probe: Option<&api::MediaSourceInfo>, index: Option<i32>) -> bool {
    let (Some(probe), Some(index)) = (probe, index) else {
        return false;
    };
    probe
        .media_streams
        .iter()
        .any(|s| {
            s.index == i64::from(index)
                && s.type_ == api::MediaStreamType::Subtitle
                && s.delivery_method == Some(api::SubtitleDeliveryMethod::Hls)
        })
}

/// The selected audio track's ordinal among the input's audio streams.
///
/// ffmpeg resolves `-map 0:{index}` against the streams it opens, and an HLS
/// master's subtitle rendition is a stream of its own (before the variant's
/// video and audio), so a probe's absolute index can name the wrong stream -
/// two video maps and no audio was the result. `0:a:{ordinal}` is scoped by
/// type and cannot drift that way.
fn audio_stream_ordinal(
    probe: Option<&api::MediaSourceInfo>,
    selected: Option<&api::MediaStream>,
) -> Option<u32> {
    let selected = selected?;
    let ordinal = probe?
        .media_streams
        .iter()
        .filter(|s| s.type_ == api::MediaStreamType::Audio)
        .position(|s| s.index == selected.index)?;
    u32::try_from(ordinal).ok()
}

/// Shared session setup: look up or create the transcode session for an HLS
/// request. Returns the session handle and the resolved play_session_id.
/// A picked version held as the item id plays its owner with that version as
/// the source, same as PlaybackInfo and the static stream.
async fn version_as_source(
    state: &AppState,
    auth: &auth::AuthSession,
    id: Uuid,
    q: &mut api::HlsVideoQuery,
) -> Uuid {
    let (id, media_source_id) = crate::services::StreamService::version_target(
        &state.ctx,
        Some(UserId(
            auth.user
                .id,
        )),
        id,
        q.media_source_id,
    )
    .await;
    q.media_source_id = media_source_id;
    id
}

/// Whether a session's ffmpeg starts with the playlist request rather than
/// waiting for its first segment request.
///
/// Live has no first segment to wait for. A recorded TS session waits for the
/// segment, because the segment URL's `runtimeTicks` is what tells us where to
/// start. An fMP4 client asks for `init.mp4` (the `EXT-X-MAP`) before any
/// media segment, so a recorded fMP4 session has to start here too: otherwise
/// the init file waits out `init_wait` for an ffmpeg no segment request has
/// started and answers 404, and no segment request follows.
fn starts_on_playlist(is_live: bool, use_fmp4: bool) -> bool {
    is_live || use_fmp4
}

async fn create_hls_session(
    state: &AppState,
    auth: &auth::AuthSession,
    id: Uuid,
    q: &mut api::HlsVideoQuery,
) -> Result<HlsSessionResult> {
    let play_session_id = q
        .play_session_id
        .clone()
        .unwrap_or_else(|| {
            common::get_uuid()
                .as_simple()
                .to_string()
        });
    // Serialize the whole stop/lookup/create/attach sequence per
    // play_session_id, from before the first await: the lookup-or-create path
    // awaits DB queries and filesystem ops, so two requests racing for the
    // same session would otherwise each spawn their own ffmpeg process, and
    // a stop arriving meanwhile would miss the transcode being created.
    let _create_guard = TRANSCODE_CREATE_LOCKS
        .lock(play_session_id.clone())
        .await;
    let id = version_as_source(state, auth, id, q).await;

    debug!("Using play session ID: {}", play_session_id);

    let encoding_opts_hls = crate::db::Settings::get_encoding_config(
        &state
            .ctx
            .db,
    )
    .await
    .unwrap_or_default();
    let permissions =
        PlaybackPermissions::for_user(&encoding_opts_hls, Some(&auth.user));
    let video_codec_raw = q
        .video_codec
        .as_deref()
        .unwrap_or("copy");
    let audio_codec_raw = q
        .audio_codec
        .clone()
        .unwrap_or_else(|| "aac".to_string());
    let resolved_codecs = permissions.resolve_codecs(
        video_codec_raw,
        &audio_codec_raw,
        false,
        burn_subtitle_requested(
            video_codec_raw,
            q.subtitle_method == Some(api::SubtitleDeliveryMethod::Encode)
                && q.subtitle_stream_index
                    .is_some_and(|index| index >= 0),
        ),
    );

    if resolved_codecs.direct_play_only {
        if q.play_session_id
            .is_some()
        {
            state
                .ctx
                .sessions
                .stop_transcode(&play_session_id)
                .await;
        }
        return Ok(HlsSessionResult::Forbidden(
            "HLS playback requires remuxing",
        ));
    }
    let video_codec = crate::playback::codec::CodecTarget::from(resolved_codecs.video);
    let audio_codec = resolved_codecs.audio;
    let burn_subtitle = resolved_codecs.burn_subtitle;
    // Subtitle rendition triggers, evaluated once here so both the
    // reuse path (selection update / rebuild) and session creation
    // agree. The device profile stored at PlaybackInfo time is the
    // same one `create_hls_session` reads again below.
    let client_profile_early = auth
        .device
        .parsed_device_profile();
    let subtitle_method_hls =
        q.subtitle_method == Some(api::SubtitleDeliveryMethod::Hls);
    let profile_hls = crate::device_profile::profile_declares_subtitle_codec(
        client_profile_early.as_ref(),
        &crate::device_profile::SubtitleCodec::WebVtt,
        Some(api::SubtitleDeliveryMethod::Hls),
    );
    let rendition_selected = q
        .subtitle_stream_index
        .filter(|&index| index >= 0);
    let renditions_enabled = encoding_opts_hls
        .enable_hls_subtitle_renditions
        .unwrap_or(true);
    let segment_length = q
        .segment_length
        .unwrap_or(6) as u32;

    // A playlist request never starts or moves the transcode. `StartTimeTicks`
    // is the client's resume position, not a new start: the playlist is always
    // the full-length one from segment 0, and the first segment request decides
    // where ffmpeg starts (see `transcode_needs_restart`). Starting it here
    // would make a client that ignores `EXT-X-START` start at 0 and then seek,
    // restarting ffmpeg twice per attempt.
    // Burned-in subtitles are part of the video, so a different track (or
    // turning them off) needs a new transcode; a seek check alone misses it
    // for live, which ignores the start time.
    restart_on_subtitle_change(
        &state
            .ctx
            .sessions,
        &play_session_id,
        burn_subtitle,
        q.subtitle_stream_index,
    )
    .await;
    // A client that switches audio track keeps the PlaySessionId. Reusing the
    // session would keep the old track (and the codec decided for it), so
    // restart it for the requested one. Runs under `_create_guard`, so two
    // requests for the same session cannot both stop and recreate it.
    restart_on_audio_switch(
        &state
            .ctx
            .sessions,
        &play_session_id,
        q.audio_stream_index
            .map(|v| v as i32),
    )
    .await;
    // A session created before renditions were wanted has none to
    // offer. Build them in place instead of restarting ffmpeg for
    // them: renditions are sliced from the source tracks, entirely
    // independent of the A/V run, so gaining them mid-session costs
    // one media lookup, not a rebuffer. The attempted marker keeps
    // a legitimately-empty result from being rebuilt per refetch.
    if let Some(existing) = state
        .ctx
        .sessions
        .get_transcode(&play_session_id)
    {
        let gain = {
            let existing_read = existing
                .read()
                .await;
            subtitle_rendition_plan(
                subtitle_method_hls,
                profile_hls,
                rendition_selected,
                burn_subtitle,
                existing_read.is_live,
                renditions_enabled,
            )
            .is_some()
                && !existing_read.subtitle_renditions_attempted
        };
        if gain {
            gain_subtitle_renditions_in_place(
                state,
                &existing,
                &auth,
                id,
                q,
                burn_subtitle,
                client_profile_early.as_ref(),
                &encoding_opts_hls,
            )
            .await;
        }
    }
    let session = if let Some(existing) = state
        .ctx
        .sessions
        .get_transcode(&play_session_id)
    {
        update_subtitle_rendition_selection(
            &existing,
            subtitle_method_hls || profile_hls,
            rendition_selected,
            q.subtitle_stream_index,
            renditions_enabled,
        )
        .await;
        existing
    } else {
        // Fetch media info to get the stream URL. Follow the stream
        // PlaybackInfo selected (probe fallback, auto-play ranking) exactly
        // like the static stream endpoint, so the session runs on the stream
        // whose probe data the client was given.
        let selected =
            crate::services::stream_service::StreamService::selected_stream_id(
                &state.ctx,
                Some(
                    &auth
                        .device
                        .id,
                ),
                id,
                q.media_source_id,
                q.play_session_id
                    .as_deref(),
            );
        if let Some(selected) = selected {
            debug!(%selected, media_source_id = ?q.media_source_id, "HLS session follows PlaybackInfo selection");
        }
        let media_source_id = selected
            .or(q.media_source_id)
            .unwrap_or(id);
        let media = db::Media::get_by_id(
            &state
                .ctx
                .db,
            &media_source_id,
        )
        .await?
        .context_not_found("media not found")?;

        let mut resolved_media = media.clone();
        if resolved_media.kind == db::MediaKind::StreamGroup {
            let gid = resolved_media.id;
            let scope = state
                .ctx
                .addons
                .stream_scope(
                    &state
                        .ctx
                        .db,
                    Some(
                        auth.user
                            .id,
                    ),
                )
                .await;
            let candidates = db::StreamGroup::streams_for(
                &state
                    .ctx
                    .db,
                &gid,
                &id,
                Some(scope),
            )
            .await?;
            resolved_media = candidates
                .into_iter()
                .next()
                .context_not_found("no streams available for this group")?;
        }
        // Refuse to stream a title the user's policy hides.
        if resolved_media
            .is_hidden_by_policy(
                &state
                    .ctx
                    .db,
                &auth.user,
            )
            .await?
        {
            return Err(anyhow::anyhow!("not found").context_not_found("not found"));
        }
        resolved_media.stream_scope = Some(
            state
                .ctx
                .addons
                .stream_scope(
                    &state
                        .ctx
                        .db,
                    Some(
                        auth.user
                            .id,
                    ),
                )
                .await,
        );
        if matches!(
            resolved_media.kind,
            db::MediaKind::Movie | db::MediaKind::Episode
        ) {
            let sources = resolved_media
                .streams(
                    &state
                        .ctx
                        .db,
                )
                .await?;
            resolved_media = if let Some(wanted) = q.media_source_id {
                sources
                    .iter()
                    .find(|s| s.id == wanted)
                    .cloned()
            } else {
                None
            }
            .or_else(|| {
                sources
                    .into_iter()
                    .next()
            })
            .context_not_found("no playable source found")?;
        } else if resolved_media.kind == db::MediaKind::Track {
            let sources = resolved_media
                .streams(
                    &state
                        .ctx
                        .db,
                )
                .await?;
            resolved_media = sources
                .into_iter()
                .next()
                .context_not_found("no stream found for track")?;
        }

        if let Some(crate::stream::StreamInfo {
            descriptor: crate::stream::StreamDescriptor::Torrent { info_hash, .. },
            ..
        }) = resolved_media
            .stream_info
            .as_ref()
        {
            if let Some(torrent) = state
                .ctx
                .torrent
                .read()
                .await
                .clone()
            {
                state
                    .ctx
                    .sessions
                    .retain_torrent(&play_session_id, &torrent, info_hash)
                    .await;
            }
        }

        let input_url = resolved_media
            .stream_info
            .as_ref()
            .map(|si| {
                si.descriptor
                    .server_input(
                        resolved_media.id,
                        state
                            .ctx
                            .config
                            .port,
                    )
            })
            .context_not_found("media source has no URL")?;

        let output_dir = state
            .ctx
            .sessions
            .base_dir()
            .join(&play_session_id);
        // Keep the API stable (no RunId in URLs) by reusing one on-disk path per
        // PlaySessionId and clearing stale segments when a transcode restarts.
        let _ = tokio::fs::remove_dir_all(&output_dir).await;
        // Use the URL-path item (`id`) to determine liveness so that a specific
        // stream source (MediaSourceId = stream child, kind = Stream) doesn't
        // incorrectly produce is_live = false for live-TV sessions.
        let parent_is_tv_channel = if id != media_source_id {
            let db = &state
                .ctx
                .db;
            match db::Media::get_by_id(db, &id).await {
                Ok(opt) => opt.map_or(false, |m| m.is_live()),
                Err(e) => {
                    warn!(err = %e, item_id = %id, "failed to look up parent media for is_live; treating as not-live");
                    false
                }
            }
        } else {
            false
        };
        let is_live = resolved_media.is_live() || parent_is_tv_channel;
        let source_audio = resolved_media
            .probe_data
            .as_ref()
            .and_then(|p| {
                selected_audio_stream(
                    p,
                    q.audio_stream_index
                        .map(i64::from),
                )
            });
        // ffmpeg maps the probed streams by their place in the file, never
        // by the client's index (see `InputTrack`).
        let audio_track = resolved_media
            .probe_data
            .as_ref()
            .zip(source_audio)
            .and_then(|(probe, audio)| InputTrack::of(probe, audio));
        let subtitle_track = resolved_media
            .probe_data
            .as_ref()
            .and_then(|probe| {
                InputTrack::subtitle(
                    probe,
                    q.subtitle_stream_index
                        .map(i64::from),
                )
            });
        let source_audio_codec = source_audio.and_then(|s| {
            s.codec
                .clone()
        });
        // An HLS subtitle rendition is delivered by the manifest, not mapped
        // into the transcode: burning it in would ask ffmpeg for an input
        // stream this session never opens (and kill the whole live transcode).
        let burn_subtitle = burn_subtitle
            && !is_hls_subtitle(
                resolved_media
                    .probe_data
                    .as_ref(),
                q.subtitle_stream_index,
            );
        let source_video_stream = resolved_media
            .probe_data
            .as_ref()
            .and_then(|p| p.video_stream());
        let source_video_codec = source_video_stream
            .as_ref()
            .and_then(|s| {
                s.codec
                    .clone()
            });
        // The HLS request carries no device profile, but the one the client
        // reported at PlaybackInfo time is stored on its device (parsed
        // once, above, for the rendition trigger).
        let client_profile = &client_profile_early;
        // The container PlaybackInfo chose travels on the URL, as in
        // Jellyfin; a URL without one gets the same choice from the profile.
        let segment_container = q
            .segment_container
            .as_deref()
            .and_then(SegmentContainer::from_query)
            .filter(|_| !is_live)
            .unwrap_or_else(|| {
                SegmentContainer::for_client(
                    client_profile.as_ref(),
                    video_codec.is_copy(),
                    source_video_codec.as_deref(),
                    audio_codec.is_copy(),
                    source_audio.and_then(|s| {
                        s.codec
                            .as_deref()
                    }),
                    is_live,
                )
            });
        let hls_profile = client_profile
            .as_ref()
            .and_then(|p| hls_transcoding_profile(p, segment_container));
        // Channels the client takes for audio re-encoded to `codec`. Live
        // channels always go out as stereo (see the LATM note below).
        let requested_cap = [q.transcoding_max_audio_channels, q.max_audio_channels]
            .into_iter()
            .flatten()
            .filter(|&c| c > 0)
            .min();
        let channel_cap = |codec: &str| {
            if is_live {
                return None;
            }
            let profile_cap = client_profile
                .as_ref()
                .and_then(|p| hls_client_max_channels(p, hls_profile, codec));
            min_cap(profile_cap, requested_cap)
        };
        // Re-encoded audio keeps the source layout up to the client's cap, so
        // only a source within that cap can be passed through unchanged.
        let audio_passthrough = audio_is_passthrough(
            &audio_codec_raw,
            source_audio_codec.as_deref(),
            source_audio.and_then(|s| s.channels),
            source_audio.and_then(|s| s.bit_rate),
            Some(hls_channel_cap(channel_cap(&audio_codec_raw))),
            q.audio_bit_rate
                .map(i64::from),
        );
        if permissions
            .resolve_codecs(
                video_codec_raw,
                &audio_codec_raw,
                audio_passthrough,
                burn_subtitle,
            )
            .direct_play_only
        {
            return Ok(HlsSessionResult::Forbidden(
                "HLS playback requires remuxing",
            ));
        }
        // --- Why we force audio transcoding for live channels ---
        //
        // IPTV/broadcast streams frequently carry AAC encoded in LATM format
        // (Low-overhead MPEG-4 Audio Transport Multiplex). ffprobe identifies
        // LATM streams as codec "aac" but reports sample_rate=0 because the
        // sample rate is stored implicitly inside the AudioSpecificConfig
        // bitstream rather than in an ADTS header. When ffmpeg copies these
        // bits into an HLS/TS segment without re-encoding, the resulting
        // segment still contains LATM-framed audio.
        //
        // Native clients (Swiftfin, Streamyfin, VLC) decode via OS-level
        // hardware decoders that handle LATM transparently. Safari running
        // hls.js goes through the browser's Media Source Extensions (MSE)
        // API, which only accepts standard ADTS-framed AAC. Feeding it LATM
        // produces a silent or immediately-failed decode — the segment HTTP
        // response is 200 and the bytes arrive, but the player can't present
        // any video.
        //
        // The Jellyfin Web device profile declares MaxAudioChannels=6 and
        // lists "aac" as a supported codec without any channel-count or
        // sample-rate codec-profile conditions, so our PlaybackInfo decision
        // layer has no basis on which to reject copy — it looks like a
        // perfectly legal copy of a supported codec. Jellyfin server has a
        // SampleRate<=0 guard in CanStreamCopyAudio, but that guard is gated
        // on the client explicitly requesting an AudioSampleRate, which
        // Jellyfin Web does not do; so Jellyfin server has the same gap.
        //
        // Workaround: always re-encode audio to standard ADTS AAC stereo for
        // live channels, regardless of what the client negotiated. The
        // existing audio_channels logic (None for copy) then produces the
        // stereo downmix, because `channel_cap` declares no cap for live.

        // A codec profile can cap the channels of a codec the client plays, which
        // rules out copying a source with more than that.
        let copy_exceeds_channel_limit = client_profile
            .as_ref()
            .zip(source_audio_codec.as_deref())
            .and_then(|(p, codec)| hls_codec_channel_limit(p, codec))
            .zip(source_audio.and_then(|s| s.channels))
            .is_some_and(|(limit, channels)| channels > limit);
        let resolved_audio_codec = resolve_hls_audio_codec(
            is_live,
            resolved_media
                .probe_data
                .as_ref()
                .and_then(|probe| {
                    probe
                        .container
                        .as_ref()
                }),
            source_audio_codec.as_deref(),
            segment_container,
            &audio_codec,
            hls_profile.and_then(|p| {
                p.audio_codec
                    .as_deref()
            }),
            copy_exceeds_channel_limit,
        );
        if resolved_audio_codec != audio_codec && !permissions.audio_transcoding {
            return Ok(HlsSessionResult::Forbidden(
                "HLS playback requires audio transcoding",
            ));
        }
        let audio_codec = resolved_audio_codec;
        let audio_channels = hls_audio_channels(
            &audio_codec,
            source_audio.and_then(|s| s.channels),
            channel_cap(&audio_codec.to_string()),
        );

        // Live streams have no fixed duration — skip all runtime lookups.
        let runtime_ticks = if is_live {
            0
        } else {
            // Size the playlist from the file's probed duration: a longer metadata
            // runtime lists segments ffmpeg never writes. A probe far off the
            // metadata runtime may be RemuxDB's record of another file, so then
            // the larger of the two stands, as metadata does for an unprobed file.
            let stored_ticks = resolved_media
                .runtime
                .or(media.runtime)
                .filter(|&r| r > 0)
                .and_then(|r| r.to_ticks(TickUnit::Seconds));
            let probe_ticks = resolved_media
                .probe_data
                .as_ref()
                .and_then(|p| p.run_time_ticks)
                .filter(|&t| t > 0);
            let rt = if crate::services::stream_service::implausible_runtime(
                resolved_media
                    .runtime
                    .or(media.runtime),
                probe_ticks,
            ) {
                stored_ticks.max(probe_ticks)
            } else {
                probe_ticks.or(stored_ticks)
            };
            match rt {
                Some(t) if t > 0 => t,
                _ => db::Media::get_by_id(
                    &state
                        .ctx
                        .db,
                    &id,
                )
                .await
                .ok()
                .flatten()
                .and_then(|m| m.runtime)
                .filter(|&r| r > 0)
                .and_then(|r| r.to_ticks(TickUnit::Seconds))
                .unwrap_or(0),
            }
        };
        debug!(runtime_ticks, is_live, segment_length, "transcode session");
        let source_video_profile = source_video_stream
            .as_ref()
            .and_then(|s| {
                s.profile
                    .clone()
            });
        let source_video_bit_depth = source_video_stream
            .as_ref()
            .and_then(|s| crate::playback::probe::stream_bit_depth(s));
        let source_video_level = source_video_stream
            .as_ref()
            .and_then(|s| s.level);
        let source_video_range_type = source_video_stream
            .as_ref()
            .and_then(|s| s.video_range_type);
        let source_video_width = source_video_stream
            .as_ref()
            .and_then(|s| s.width);
        let source_video_height = source_video_stream
            .as_ref()
            .and_then(|s| s.height);
        let source_frame_rate = source_video_stream
            .as_ref()
            .and_then(|s| s.real_frame_rate);
        debug!(
            ?source_video_codec,
            ?source_video_profile,
            ?source_video_level,
            ?source_video_range_type,
            source_video_width,
            source_video_height,
            source_frame_rate,
            "source video codec for HLS session"
        );
        let session_video_bitrate = if video_codec.is_copy() {
            None
        } else {
            Some(crate::playback::engine::effective_video_bitrate(
                resolved_media
                    .probe_data
                    .as_ref()
                    .and_then(|p| p.video_bitrate()),
                q.video_bit_rate
                    .map(i64::from),
                q.max_streaming_bitrate,
            ))
        };
        let session_hw_accel = if video_codec.is_copy() {
            None
        } else {
            match encoding_opts_hls
                .hardware_acceleration_type
                .unwrap_or_default()
            {
                HardwareAccelerationType::None => None,
                hw => Some(hw.to_string()),
            }
        };
        let (rendition_list, rendition_default, rendition_probe, rendition_attempted) =
            subtitle_renditions_for(
                state,
                &resolved_media,
                &auth
                    .device
                    .id,
                id,
                media_source_id,
                q,
                burn_subtitle,
                is_live,
                runtime_ticks,
                client_profile_early.as_ref(),
                &encoding_opts_hls,
            )
            .await;
        let session = TranscodeSession::new(
            play_session_id.clone(),
            auth.user
                .id,
            id,
            media_source_id,
            input_url.clone(),
            output_dir,
            video_codec.clone(),
            audio_codec.clone(),
            q.audio_stream_index
                .map(|v| v as i32)
                .filter(|&v| v >= 0),
            q.subtitle_stream_index
                .map(|v| v as i32),
            burn_subtitle,
            segment_length,
            // Parse reasons from query param (set by playbackinfo on the transcoding URL)
            q.transcode_reasons
                .as_deref()
                .map(api::TranscodeReasons::from_query_value)
                .unwrap_or_default(),
            runtime_ticks,
            is_live,
            source_video_codec,
            source_audio_codec,
            q.video_codec_tag
                .clone(),
            source_video_profile,
            source_video_level,
            source_video_range_type,
            source_video_width,
            source_video_height,
            source_frame_rate,
            session_video_bitrate,
            session_hw_accel,
        );

        {
            let mut session = session
                .write()
                .await;
            session.audio_channels = audio_channels;
            session.source_audio_index = source_audio.map(|s| s.index as i32);
            session.audio_track = audio_track;
            session.subtitle_track = subtitle_track;
            session.subtitle_renditions = rendition_list;
            session.subtitle_rendition_default = rendition_default;
            session.subtitle_probe = rendition_probe;
            session.subtitle_renditions_attempted = rendition_attempted;
            session.source_audio_ordinal = audio_stream_ordinal(
                resolved_media
                    .probe_data
                    .as_ref(),
                source_audio,
            );
            session.segment_container = Some(segment_container);
            session.input_is_hls = resolved_media.probes_as_hls();
            session.source_video_bit_depth = source_video_bit_depth;
            session.max_width = q
                .max_width
                .map(|v| v as u32);
            session.max_height = q
                .max_height
                .map(|v| v as u32);
        }
        if !state
            .ctx
            .sessions
            .attach_transcode(
                &play_session_id,
                &auth
                    .device
                    .id,
                session.clone(),
            )
            .await
        {
            return Err(anyhow::anyhow!("shutting down")
                .context_internal("server is shutting down"));
        }

        // A recorded title starts on its first segment request (see
        // `transcode_needs_restart`), which is where the resume position is
        // known; a live stream has no first segment to wait for and starts now.
        let _session_clone = session.clone();
        let encoding_opts = encoding_opts_hls.clone();
        let params = crate::playback::engine::TranscodeParams {
            input_url,
            input_is_hls: resolved_media.probes_as_hls(),
            output_dir: session
                .read()
                .await
                .output_dir
                .clone(),
            video_codec: video_codec.clone(),
            audio_codec: audio_codec.clone(),
            segment_length,
            start_time_ticks: None,
            max_width: q
                .max_width
                .map(|v| v as u32),
            max_height: q
                .max_height
                .map(|v| v as u32),
            video_bitrate: session_video_bitrate,
            audio_bitrate: q
                .audio_bit_rate
                .map(|v| v as u32),
            audio_channels,
            audio_track,
            subtitle_track,
            audio_stream_index: q
                .audio_stream_index
                .map(|v| v as i32)
                .filter(|&v| v >= 0),
            audio_stream_ordinal: audio_stream_ordinal(
                resolved_media
                    .probe_data
                    .as_ref(),
                source_audio,
            ),
            subtitle_stream_index: q
                .subtitle_stream_index
                .map(|v| v as i32),
            burn_subtitle,
            subtitle_width: None,
            subtitle_height: None,
            encoding_preset: encoding_opts.encoding_preset,
            source_video_codec: session
                .read()
                .await
                .source_video_codec
                .clone(),
            source_audio_codec: session
                .read()
                .await
                .source_audio_codec
                .clone(),
            hevc_copy_tag: session
                .read()
                .await
                .hevc_copy_tag
                .clone(),
            segment_container: Some(segment_container),
            source_frame_rate,
            accelerator: hw_accel::for_source(
                &encoding_opts,
                session
                    .read()
                    .await
                    .source_video_codec
                    .as_deref(),
                source_video_bit_depth,
            ),
            source_video_range_type,
            enable_tonemapping: encoding_opts
                .enable_tonemapping
                .unwrap_or(false),
            enable_vpp_tonemapping: encoding_opts
                .enable_vpp_tonemapping
                .unwrap_or(false),
            tonemapping_algorithm: encoding_opts
                .tonemapping_algorithm
                .unwrap_or_else(|| "hable".to_string()),
            tonemapping_desat: encoding_opts
                .tonemapping_desat
                .unwrap_or(0.0),
            tonemapping_peak: encoding_opts
                .tonemapping_peak
                .unwrap_or(0.0),
            allow_hevc_encoding: encoding_opts
                .allow_hevc_encoding
                .unwrap_or(false),
            allow_av1_encoding: encoding_opts
                .allow_av1_encoding
                .unwrap_or(false),
            h264_crf: encoding_opts
                .h264_crf
                .unwrap_or(23),
            is_live,
            normalize_audio_loudness: encoding_opts
                .normalize_audio_loudness
                .unwrap_or(false),
        };

        // Spawn the transcode task with proper error handling
        let media_title_for_log = resolved_media
            .title
            .clone();
        let transcode_reasons_for_log = q
            .transcode_reasons
            .clone();
        let log_user = auth
            .user
            .username
            .clone();
        let log_client = auth
            .device
            .app_name
            .clone();
        let play_session_id_for_log = play_session_id.clone();
        let video_transcoding_enabled = encoding_opts
            .enable_video_transcoding
            .unwrap_or(true);
        let session_clone = session.clone();
        let mut params = params;
        let start_on_playlist = starts_on_playlist(
            is_live,
            session
                .read()
                .await
                .use_fmp4(),
        );
        if start_on_playlist && !is_live {
            // A recorded fMP4 session starts here, so the playlist's
            // `StartTimeTicks` (the resume position) is where it has to
            // start. A recorded TS session starts later, from the first
            // segment request's `runtimeTicks`, and leaves this unset.
            params.start_time_ticks = q.start_time_ticks;
        }
        tokio::spawn(async move {
            if !start_on_playlist {
                return;
            }
            let play_session_id = play_session_id_for_log;
            let start_secs = params
                .start_time_ticks
                .unwrap_or(0)
                / 10_000_000;
            let resolution = match (params.max_width, params.max_height) {
                (Some(w), Some(h)) => format!("{}x{}", w, h),
                (Some(w), None) => format!("{}w", w),
                (None, Some(h)) => format!("{}h", h),
                _ => "native".to_string(),
            };
            info!(
                play_session_id = %play_session_id,
                title = %media_title_for_log,
                user = %log_user,
                client = %log_client,
                video_codec = %params.video_codec,
                audio_codec = %params.audio_codec,
                resolution,
                video_bitrate = ?params.video_bitrate,
                hw_accel = ?params.accelerator.as_type(),
                transcode_reasons = ?transcode_reasons_for_log,
                start_secs,
                video_transcoding_enabled,
                "▶ Playback started (transcode)"
            );
            if let Err(e) =
                crate::playback::engine::start_transcode(session_clone, params).await
            {
                error!("Transcode failed: {:#}", e);
            }
        });

        session
    };

    let served = {
        let session = session
            .read()
            .await;
        ServedPlayback::Ffmpeg {
            video: FfmpegTrack::new(
                &session.video_codec,
                session
                    .source_video_codec
                    .as_deref(),
            ),
            audio: FfmpegTrack::new(
                &session.audio_codec,
                session
                    .source_audio_codec
                    .as_deref(),
            ),
            progress: None,
        }
    };
    state
        .ctx
        .sessions
        .record_server_play_method(&play_session_id, served);

    Ok(HlsSessionResult::Transcode(session, play_session_id))
}

#[get("/videos/{id}/master.m3u8")]
pub async fn master_hls_video(
    State(state): State<AppState>,
    auth: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(mut q): Query<api::HlsVideoQuery>,
) -> Result<impl IntoResponse> {
    debug!("master_hls_video: item_id={}, q={:?}", id, q);
    let session = match create_hls_session(&state, &auth, id, &mut q).await {
        Ok(HlsSessionResult::Transcode(session, _)) => session,
        Ok(HlsSessionResult::Forbidden(detail)) => {
            return Err(anyhow::anyhow!("Forbidden").context_forbidden(detail));
        }
        Err(_) => {
            return Ok(axum::response::Redirect::temporary("/videos/no-streams")
                .into_response());
        }
    };
    // The request's selected subtitle, not the session's construction-time
    // field: a client switching tracks under the same PlaySessionId must get
    // DEFAULT on the track it just asked for.
    let selected_subtitle = q
        .subtitle_stream_index
        .map(i64::from);
    let (media_source_id, play_session_id, mut master_playlist) = {
        let session_read = session
            .read()
            .await;
        (
            session_read.media_source_id,
            session_read
                .id
                .clone(),
            crate::playback::engine::generate_master_playlist(&session_read),
        )
    };
    // A source that is itself an HLS master can carry subtitle renditions
    // ffprobe never reports. The probe stored only their metadata (never
    // their token-bearing URIs), so the master is read again here and the
    // resolved routes are snapshotted under this session: a later rendition
    // request serves exactly what this master advertised, even if the
    // provider has reordered its playlist since.
    if let Ok(Some(source)) = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &media_source_id,
    )
    .await
    {
        // Optional work on the master's critical path: the upstream master
        // read can take seconds (or the HTTP timeout) on a cold cache. Bound
        // it; a client that times out waiting for its master is worse than
        // one that gets no renditions this time (the read keeps its cache for
        // the next request).
        if let Ok(Some(snapshot)) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            source_subtitle_routes(&state, &source),
        )
        .await
        {
            let advertised: Vec<_> = snapshot
                .routes
                .iter()
                .map(RenditionRoute::advertised)
                .collect();
            let encoded_session =
                crate::playback::hls_master::encode_uri_component(&play_session_id);
            master_playlist = crate::playback::hls_master::add_subtitle_renditions(
                &master_playlist,
                &advertised,
                selected_subtitle,
                |index| {
                    format!(
                        "subs/upstream/{index}/subtitles.m3u8?PlaySessionId={encoded_session}"
                    )
                },
            );
            state
                .ctx
                .store
                .save(
                    rendition_snapshot_key(&play_session_id, media_source_id),
                    snapshot,
                    RENDITION_SNAPSHOT_TTL,
                );
        }
    }
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/vnd.apple.mpegurl")
        .header("Cache-Control", "no-cache, no-store")
        .body(Body::from(master_playlist))
        .unwrap())
}

/// A rendition advertised in the session master, with the upstream URI the
/// client's later requests are served from. The URI carries the source's
/// token, so the snapshot lives in the in-memory store, never in probe data.
#[derive(Clone)]
struct RenditionRoute {
    index: i64,
    rendition: crate::playback::hls_master::SubtitleRendition,
    url: url::Url,
}

impl std::fmt::Debug for RenditionRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenditionRoute")
            .field("index", &self.index)
            .field(
                "name",
                &self
                    .rendition
                    .name,
            )
            .field(
                "language",
                &self
                    .rendition
                    .language,
            )
            .finish_non_exhaustive()
    }
}

impl RenditionRoute {
    fn advertised(&self) -> crate::playback::hls_master::AdvertisedRendition {
        crate::playback::hls_master::AdvertisedRendition {
            index: self.index,
            rendition: crate::playback::hls_master::SubtitleRendition {
                uri: self
                    .url
                    .to_string(),
                ..self
                    .rendition
                    .clone()
            },
        }
    }
}

/// What a session's master advertised: the master it was read from (with the
/// request headers only that origin may receive) and one route per rendition.
#[derive(Clone)]
struct RenditionSnapshot {
    master: url::Url,
    request_headers: std::collections::HashMap<String, String>,
    routes: Vec<RenditionRoute>,
}

impl std::fmt::Debug for RenditionSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenditionSnapshot")
            .field(
                "master",
                &crate::playback::probe::redact_url(
                    self.master
                        .as_str(),
                ),
            )
            .field("routes", &self.routes)
            .finish_non_exhaustive()
    }
}

/// How long a snapshot is trusted. A master can rotate its token or change
/// its renditions, so this is short; the key also carries the media source,
/// and a failed upstream read drops the snapshot instead of pinning it.
const RENDITION_SNAPSHOT_TTL: std::time::Duration =
    std::time::Duration::from_secs(60 * 60);

fn rendition_snapshot_key(play_session_id: &str, media_source_id: Uuid) -> String {
    format!("hls-subtitle-routes:{play_session_id}:{media_source_id}")
}

/// The source's HLS subtitle streams, in the order the probe appended them.
fn hls_subtitle_streams(source: &db::Media) -> Vec<&api::MediaStream> {
    let mut streams: Vec<&api::MediaStream> = source
        .probe_data
        .iter()
        .flat_map(|probe| {
            probe
                .media_streams
                .iter()
        })
        .filter(|s| {
            s.type_ == api::MediaStreamType::Subtitle
                && s.delivery_method == Some(api::SubtitleDeliveryMethod::Hls)
        })
        .collect();
    streams.sort_by_key(|s| s.index);
    streams
}

/// The HTTP URL of `source`'s stream and the request headers it needs.
fn source_http(
    source: &db::Media,
) -> Option<(&str, &std::collections::HashMap<String, String>)> {
    match source
        .stream_info
        .as_ref()
        .map(|si| &si.descriptor)
    {
        Some(crate::stream::StreamDescriptor::Http {
            url,
            request_headers,
            ..
        }) => Some((url, request_headers)),
        _ => None,
    }
}

/// Read `source`'s master and pair each advertised HLS subtitle stream with
/// its rendition by identity (name, then unique language), never by position:
/// a provider may reorder or drop `EXT-X-MEDIA` entries between the probe and
/// this read. Ambiguous or missing matches are skipped, and a master with
/// fewer renditions than streams is reported rather than mispaired.
async fn source_subtitle_routes(
    state: &AppState,
    source: &db::Media,
) -> Option<RenditionSnapshot> {
    use crate::playback::{
        hls_master,
        hls_upstream::{self, HlsUpstream},
    };
    let streams = hls_subtitle_streams(source);
    if streams.is_empty() {
        return None;
    }
    let (url, request_headers) = source_http(source)?;
    let upstream = HlsUpstream::new(url, request_headers.clone())?;
    let master = hls_upstream::master_playlist(
        &state
            .ctx
            .store,
        source.id,
        &upstream,
    )
    .await?;
    if master
        .renditions
        .len()
        < streams.len()
    {
        debug!(
            id = %source.id,
            streams = streams.len(),
            renditions = master.renditions.len(),
            "HLS master has fewer renditions than the probe advertised"
        );
    }
    let routes: Vec<RenditionRoute> = streams
        .iter()
        .filter_map(|stream| {
            let rendition = match_rendition(&master.renditions, stream)?;
            let url = hls_master::resolve_uri(&master.url, &rendition.uri)?;
            Some(RenditionRoute {
                index: stream.index,
                rendition: rendition.clone(),
                url,
            })
        })
        .collect();
    (!routes.is_empty()).then(|| RenditionSnapshot {
        master: master.url,
        request_headers: request_headers.clone(),
        routes,
    })
}

/// Where one advertised rendition is served from, for the session that
/// advertised it.
struct RenditionSource {
    url: url::Url,
    upstream: HlsUpstream,
    segment_container: SegmentContainer,
    /// A live rendition is served as a bounded window (see
    /// `hls_master::LIVE_SUBTITLE_WINDOW_SECS`) and aligned to the video
    /// playlist; a recorded one in full.
    is_live: bool,
    /// Where the video transcode writes its playlist and segments, for the
    /// PTS timeline a rendition is aligned against.
    output_dir: std::path::PathBuf,
    /// The transcode's start offset: a seek restarts it, and the PTS timeline
    /// cached for the previous run no longer applies.
    start_time_secs: u32,
}

/// Resolve the upstream playlist of rendition `index` for
/// `play_session_id`.
///
/// The snapshot the master wrote is authoritative and needs no database read:
/// it holds the exact URI that was advertised, so a provider reordering its
/// `EXT-X-MEDIA` entries cannot make this serve another track. Without one
/// (the server restarted mid-session) the master is read again and the
/// rendition matched by name or language, never by position.
async fn subtitle_rendition_source(
    state: &AppState,
    index: i64,
    play_session_id: &str,
) -> Result<RenditionSource> {
    use crate::playback::{hls_master, hls_upstream};
    let session = state
        .ctx
        .sessions
        .get_transcode(play_session_id)
        .context_not_found("transcode session not found")?;
    let (media_source_id, segment_container, is_live, output_dir, start_time_secs) = {
        let session = session
            .read()
            .await;
        (
            session.media_source_id,
            session.segment_container(),
            session.is_live,
            session
                .output_dir
                .clone(),
            session.start_time_secs,
        )
    };
    if let Some(snapshot) = state
        .ctx
        .store
        .get::<RenditionSnapshot>(rendition_snapshot_key(
            play_session_id,
            media_source_id,
        ))
        && let Some(route) = snapshot
            .routes
            .iter()
            .find(|route| route.index == index)
    {
        let upstream = HlsUpstream::new(
            snapshot
                .master
                .as_str(),
            snapshot
                .request_headers
                .clone(),
        )
        .ok_or_else(|| {
            anyhow::anyhow!("invalid stream URL")
                .context_bad_gateway("invalid stream URL")
        })?;
        return Ok(RenditionSource {
            url: route
                .url
                .clone(),
            upstream,
            segment_container,
            is_live,
            output_dir,
            start_time_secs,
        });
    }
    let source = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &media_source_id,
    )
    .await?
    .context_not_found("media source not found")?;
    let (url, request_headers) =
        source_http(&source).context_not_found("subtitle rendition not found")?;
    let upstream = HlsUpstream::new(url, request_headers.clone()).ok_or_else(|| {
        anyhow::anyhow!("invalid stream URL").context_bad_gateway("invalid stream URL")
    })?;
    let stream = source
        .probe_data
        .iter()
        .flat_map(|probe| {
            probe
                .media_streams
                .iter()
        })
        .find(|s| {
            s.index == index
                && s.type_ == api::MediaStreamType::Subtitle
                && s.delivery_method == Some(api::SubtitleDeliveryMethod::Hls)
        })
        .context_not_found("subtitle rendition not found")?;
    let master = hls_upstream::master_playlist(
        &state
            .ctx
            .store,
        source.id,
        &upstream,
    )
    .await
    .ok_or_else(|| {
        anyhow::anyhow!("subtitle master unavailable")
            .context_bad_gateway("subtitle master unavailable")
    })?;
    let rendition = match_rendition(&master.renditions, stream)
        .context_not_found("subtitle rendition not found")?;
    let url = hls_master::resolve_uri(&master.url, &rendition.uri)
        .context_not_found("subtitle rendition URI is invalid")?;
    debug!(
        id = %source.id,
        index,
        "resolved HLS subtitle rendition by attributes"
    );
    Ok(RenditionSource {
        url,
        upstream,
        segment_container,
        is_live,
        output_dir,
        start_time_secs,
    })
}

/// Whether two language tags name the same language: both are folded to
/// two-letter ISO 639-1 when possible (`en`/`eng`, `fre`/`fra`), and compared
/// case-insensitively otherwise.
fn languages_match(a: &str, b: &str) -> bool {
    let key = |value: &str| {
        remux_sdks::remux::lang_to_two_letter(crate::playback::probe::normalize_lang(
            value,
        ))
    };
    match (key(a), key(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// The rendition matching `stream`'s advertised attributes: its title (the
/// upstream `NAME`) first, else its language when exactly one rendition has
/// it. `None` rather than a guess when the match is ambiguous.
fn match_rendition<'a>(
    renditions: &'a [crate::playback::hls_master::SubtitleRendition],
    stream: &api::MediaStream,
) -> Option<&'a crate::playback::hls_master::SubtitleRendition> {
    if let Some(title) = stream
        .title
        .as_deref()
    {
        let title = title.trim();
        let named: Vec<_> = renditions
            .iter()
            .filter(|rendition| {
                rendition
                    .name
                    .as_deref()
                    .is_some_and(|name| {
                        name.trim()
                            .eq_ignore_ascii_case(title)
                    })
            })
            .collect();
        if let [only] = named.as_slice() {
            return Some(*only);
        }
    }
    let language = stream
        .language
        .as_deref()?;
    let same_language: Vec<_> = renditions
        .iter()
        .filter(|rendition| {
            rendition
                .language
                .as_deref()
                .is_some_and(|rendition| languages_match(rendition, language))
        })
        .collect();
    match same_language.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

/// Forget everything derived from a session's master, so the next request
/// re-reads it (a rotated token or a reordered rendition list).
async fn invalidate_rendition_caches(state: &AppState, play_session_id: &str) {
    let Some(session) = state
        .ctx
        .sessions
        .get_transcode(play_session_id)
    else {
        return;
    };
    let media_source_id = session
        .read()
        .await
        .media_source_id;
    // The snapshot holds the rendition URIs the playlist cache is keyed by;
    // a negatively cached playlist for one of them would otherwise keep
    // failing for its whole TTL even after the master was re-read.
    if let Some(snapshot) = state
        .ctx
        .store
        .get::<RenditionSnapshot>(rendition_snapshot_key(
            play_session_id,
            media_source_id,
        ))
    {
        for route in &snapshot.routes {
            state
                .ctx
                .store
                .delete(format!("hls-subtitle-playlist:{}", route.url));
        }
    }
    for key in state
        .ctx
        .store
        .scan_keys(&format!("hls-subtitle-routes:{play_session_id}:"))
    {
        state
            .ctx
            .store
            .delete(key);
    }
    for key in state
        .ctx
        .store
        .scan_keys(&format!("hls-master:{media_source_id}:"))
    {
        state
            .ctx
            .store
            .delete(key);
    }
}

/// The upstream rendition playlist (text, final URL), cached for a few
/// seconds and single-flighted by upstream URL: every player of a channel
/// polls it, and a burst of segment requests must not open a burst of
/// upstream reads.
async fn rendition_playlist(
    state: &AppState,
    source: &RenditionSource,
) -> Result<std::sync::Arc<(String, url::Url)>> {
    use crate::playback::{hls_upstream, probe};
    let key = format!("hls-subtitle-playlist:{}", source.url);
    hls_upstream::cached(
        &state
            .ctx
            .store,
        key,
        hls_upstream::PLAYLIST_TTL,
        |playlist: &(String, url::Url)| {
            playlist
                .0
                .len() as u32
        },
        || async {
            match source
                .upstream
                .get_text(&source.url, hls_upstream::PLAYLIST_MAX_BYTES)
                .await
            {
                Ok(playlist) => Some(playlist),
                Err(error) => {
                    debug!(
                        error = %probe::redact_urls_in(&error.to_string()),
                        "subtitle rendition unavailable"
                    );
                    None
                }
            }
        },
    )
    .await
    .ok_or_else(|| {
        anyhow::anyhow!("subtitle rendition unavailable")
            .context_bad_gateway("subtitle rendition unavailable")
    })
}

/// [`rendition_playlist`], retrying once from a freshly read master after a
/// failure: a rotated token or a reordered playlist is fixed that way, while
/// a dead upstream still answers 502.
async fn rendition_playlist_with_retry(
    state: &AppState,
    index: i64,
    play_session_id: &str,
) -> Result<(RenditionSource, std::sync::Arc<(String, url::Url)>)> {
    let source = subtitle_rendition_source(state, index, play_session_id).await?;
    match rendition_playlist(state, &source).await {
        Ok(playlist) => Ok((source, playlist)),
        Err(first) => {
            debug!(
                index,
                "subtitle rendition failed, re-reading the master once"
            );
            invalidate_rendition_caches(state, play_session_id).await;
            let source =
                subtitle_rendition_source(state, index, play_session_id).await?;
            match rendition_playlist(state, &source).await {
                Ok(playlist) => Ok((source, playlist)),
                Err(_) => Err(first),
            }
        }
    }
}

/// Refuse a rendition whose segments are not plain WebVTT before advertising
/// or proxying them (see `hls_master::subtitle_playlist_is_proxyable`).
fn require_proxyable_playlist(playlist: &str) -> Result<()> {
    if crate::playback::hls_master::subtitle_playlist_is_proxyable(playlist) {
        Ok(())
    } else {
        Err(anyhow::anyhow!("subtitle rendition is not plain WebVTT")
            .context_not_found("subtitle rendition is not plain WebVTT"))
    }
}

/// A cache key for one segment: the resolved URI and its discontinuity scope,
/// not the session that asked, so sessions reading the same upstream share
/// the entry.
fn segment_cache_key(url: &url::Url, discontinuity: u64) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.as_str()
        .hash(&mut hasher);
    discontinuity.hash(&mut hasher);
    format!("hls-subtitle-segment:{:016x}", hasher.finish())
}

/// How long the video PTS timeline is reused: the playlist grows every few
/// seconds, the relation between its positions and PTS does not.
const VIDEO_TIMELINE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn video_timeline_key(play_session_id: &str, start_time_secs: u32) -> String {
    // A seek restarts the video transcode at another start offset: the PTS
    // relation cached for the old run would misplace every cue.
    format!("hls-video-timeline:{play_session_id}:{start_time_secs}")
}

/// The segments of a variant playlist as `(media sequence + position,
/// EXTINF seconds, URI)`.
fn variant_playlist_entries(playlist: &str) -> Vec<(u64, f64, String)> {
    let mut media_sequence = 0u64;
    let mut position = 0u64;
    let mut duration = 0.0;
    let mut entries = Vec::new();
    for line in playlist.lines() {
        let line = line
            .trim_start_matches('\u{feff}')
            .trim();
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = value
                .trim()
                .parse()
                .unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            duration = value
                .split(',')
                .next()
                .and_then(|duration| {
                    duration
                        .trim()
                        .parse()
                        .ok()
                })
                .unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            entries.push((
                media_sequence.saturating_add(position),
                duration,
                line.to_string(),
            ));
            position = position.saturating_add(1);
        }
    }
    entries
}

/// The first field of ffprobe's CSV output (`csv=p=0` terminates the
/// single field with a comma, e.g. `"13486.739000,"`), parsed as a PTS
/// in seconds. The trailing comma must go or the parse always fails.
fn first_packet_pts(output: &str) -> Option<f64> {
    output
        .lines()
        .next()?
        .trim()
        .trim_end_matches(',')
        .trim()
        .parse()
        .ok()
}

/// The first video PTS of a segment, in seconds.
async fn probe_first_video_pts(path: &std::path::Path) -> Option<f64> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new(crate::tools::ffprobe())
            .hide_console()
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
                "-read_intervals",
                "%+#1",
            ])
            .arg(path)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output
        .status
        .success()
    {
        return None;
    }
    first_packet_pts(&String::from_utf8_lossy(&output.stdout))
}

/// Extends a cached video timeline with segments appended since it was
/// built, deriving their PTS from the last cached entry forward. Entries
/// the playlist's sliding window has dropped are trimmed. `None` when the
/// playlist has jumped past the cache (a gap no extension can bridge):
/// the caller recomputes from a fresh probe instead.
fn extend_video_timeline(
    cached: &[crate::playback::hls_master::VideoTimelineEntry],
    entries: &[(u64, f64, String)],
) -> Option<Vec<crate::playback::hls_master::VideoTimelineEntry>> {
    use crate::playback::hls_master::VideoTimelineEntry;
    let last = cached.last()?;
    let first = entries.first()?;
    if first.0 > last.sequence + 1 {
        return None;
    }
    let mut out: Vec<_> = cached
        .iter()
        .filter(|entry| entry.sequence >= first.0)
        .cloned()
        .collect();
    let mut pts = last.pts + (last.duration * 90_000.0).round() as i64;
    for (sequence, duration, _) in entries
        .iter()
        .filter(|entry| entry.0 > last.sequence)
    {
        out.push(VideoTimelineEntry {
            sequence: *sequence,
            duration: *duration,
            pts,
        });
        pts += (*duration * 90_000.0).round() as i64;
    }
    Some(out)
}

/// The video playlist's segments with their PTS, so a subtitle rendition can
/// be renumbered into the same timeline. One existing segment is probed (the
/// newest, so a sliding window never loses the anchor) and every other PTS is
/// derived from the playlist's own EXTINF durations. A cached timeline is
/// extended in place as the playlist grows instead of freezing at the
/// segments that existed when it was built — a frozen timeline starves
/// the aligned subtitle playlist, then disengages it mid-session.
async fn video_timeline(
    state: &AppState,
    play_session_id: &str,
    start_time_secs: u32,
    output_dir: &std::path::Path,
) -> Option<std::sync::Arc<Vec<crate::playback::hls_master::VideoTimelineEntry>>> {
    use crate::playback::hls_master;
    let key = video_timeline_key(play_session_id, start_time_secs);
    if let Some(cached) = state
        .ctx
        .store
        .get::<Vec<hls_master::VideoTimelineEntry>>(key.clone())
    {
        // Extend with whatever the playlist has grown since: the cached
        // snapshot alone would freeze the aligned subtitle playlist at
        // the segments that existed at first probe. Only a gap (the
        // playlist jumped past the cache) falls through to a re-probe.
        let playlist_path = output_dir.join("main.m3u8");
        if let Ok(playlist) = tokio::fs::read_to_string(&playlist_path).await {
            let entries = variant_playlist_entries(&playlist);
            match extend_video_timeline(&cached, &entries) {
                Some(extended) => {
                    let timeline = std::sync::Arc::new(extended);
                    // Every request reads the playlist; only a grown one
                    // needs writing back to the store.
                    if *timeline != *cached {
                        state
                            .ctx
                            .store
                            .save_with_weight(
                                key,
                                (*timeline).clone(),
                                (std::mem::size_of::<hls_master::VideoTimelineEntry>()
                                    * timeline.len())
                                    as u32,
                                VIDEO_TIMELINE_TTL,
                            );
                    }
                    return Some(timeline);
                }
                None => {
                    let gap = entries
                        .first()
                        .is_some_and(|first| {
                            cached
                                .last()
                                .is_some_and(|last| first.0 > last.sequence + 1)
                        });
                    if !gap {
                        return Some(cached);
                    }
                }
            }
        } else {
            return Some(cached);
        }
    }
    let playlist = tokio::fs::read_to_string(output_dir.join("main.m3u8"))
        .await
        .ok()?;
    let entries = variant_playlist_entries(&playlist);
    if entries.is_empty() {
        return None;
    }
    let mut starts = Vec::with_capacity(entries.len());
    let mut elapsed = 0.0;
    for (_, duration, _) in &entries {
        starts.push(elapsed);
        elapsed += *duration;
    }
    let mut anchor = None;
    for (position, (_, _, uri)) in entries
        .iter()
        .enumerate()
        .rev()
    {
        let path = output_dir.join(uri);
        if tokio::fs::metadata(&path)
            .await
            .is_ok()
            && let Some(pts) = probe_first_video_pts(&path).await
        {
            // Newest first; a segment still being written may not probe
            // yet, in which case an older one anchors just as well.
            anchor = Some((starts[position], pts));
            break;
        }
    }
    let (anchor_start, anchor_pts) = anchor?;
    let timeline: Vec<_> = entries
        .iter()
        .enumerate()
        .map(
            |(position, (sequence, duration, _))| hls_master::VideoTimelineEntry {
                sequence: *sequence,
                duration: *duration,
                pts: ((anchor_pts + (starts[position] - anchor_start)) * 90_000.0)
                    .round() as i64,
            },
        )
        .collect();
    let timeline = std::sync::Arc::new(timeline);
    state
        .ctx
        .store
        .save_with_weight(
            key,
            (*timeline).clone(),
            (std::mem::size_of::<hls_master::VideoTimelineEntry>() * timeline.len())
                as u32,
            VIDEO_TIMELINE_TTL,
        );
    Some(timeline)
}

/// One upstream subtitle segment, through the shared segment cache.
///
/// `Some(body)` is the fragment's bytes. `Some` with an empty body means the
/// upstream no longer has it: the live window moved past it and answered
/// 404/410. That is not a failure - the playlist listed the fragment, and
/// dropping the whole rendition over one expired fragment serves nobody.
/// `None` is a retryable failure (network, 5xx, oversized body), which the
/// caller answers with an error so the client can retry.
async fn cached_segment(
    store: &remux_utils::Store,
    source: &RenditionSource,
    segment: &crate::playback::hls_master::SubtitleSegment,
    playlist_url: &url::Url,
) -> Option<std::sync::Arc<Vec<u8>>> {
    use crate::playback::{hls_master, hls_upstream};
    let url = hls_master::resolve_uri(playlist_url, &segment.uri)?;
    let key = segment_cache_key(&url, segment.discontinuity);
    hls_upstream::cached(
        store,
        key,
        hls_upstream::SEGMENT_TTL,
        |body: &Vec<u8>| body.len() as u32,
        || async {
            match source
                .upstream
                .get(&url, hls_upstream::SEGMENT_MAX_BYTES)
                .await
            {
                Ok(document) => Some(document.body),
                Err(error)
                    if hls_upstream::upstream_status(&error)
                        .is_some_and(|status| status.is_gone()) =>
                {
                    debug!(
                        error = %crate::playback::probe::redact_urls_in(&error.to_string()),
                        "subtitle segment expired upstream"
                    );
                    // Cached as a success for the segment TTL: an expired
                    // fragment stays gone, and re-asking on every request
                    // would only repeat the 404.
                    Some(Vec::new())
                }
                Err(error) => {
                    debug!(
                        error = %crate::playback::probe::redact_urls_in(&error.to_string()),
                        "subtitle segment unavailable"
                    );
                    None
                }
            }
        },
    )
    .await
}

#[derive(serde::Deserialize)]
pub struct SubtitleSegmentQuery {
    #[serde(alias = "PlaySessionId")]
    play_session_id: Option<String>,
    /// Comma-separated upstream subtitle sequences falling in this slot:
    /// an aligned slot shorter than the covered span merges several.
    #[serde(alias = "Sub")]
    sub: Option<String>,
    /// `1` when the URI was written by the aligned playlist; the path number
    /// is then a video sequence, whose PTS anchors the timestamp map.
    #[serde(alias = "Aligned")]
    aligned: Option<u8>,
}

/// The subtitle rendition playlist proxied from the source's HLS master,
/// rewritten so its segments point back at this server (see
/// `subtitle_rendition_segment`).
///
/// `None` means the session has no upstream rendition snapshot for this index
/// (the generated-rendition route handles those): `PlaySessionId` is the
/// bearer capability (a player fetching subtitles sends no auth header), and
/// the session it names resolves the source.
async fn upstream_subtitle_playlist_proxy(
    state: &AppState,
    index: i64,
    play_session_id: &str,
) -> Result<Option<String>> {
    state
        .ctx
        .sessions
        .ping(play_session_id);
    let Ok((source, playlist)) =
        rendition_playlist_with_retry(state, index, play_session_id).await
    else {
        return Ok(None);
    };
    require_proxyable_playlist(&playlist.0)?;
    let encoded_session =
        crate::playback::hls_master::encode_uri_component(play_session_id);
    // A live rendition is renumbered into the video playlist's sequence
    // space, so hls.js matches each subtitle fragment to the video fragment
    // it is playing. The upstream rendition has its own timeline (it starts
    // when the caption session does) and its X-TIMESTAMP-MAP can be a few
    // seconds off; both are resolved against the video PTS timeline.
    let aligned = if source.is_live {
        if let Some(timeline) = video_timeline(
            state,
            play_session_id,
            source.start_time_secs,
            &source.output_dir,
        )
        .await
        {
            // The playlist's first segment may already have scrolled out
            // of the upstream's retention by the time it is fetched;
            // walk forward a few segments and back the map out by the
            // skipped EXTINF durations instead of giving up alignment.
            let mut first_map = None;
            let mut elapsed = 0i64;
            for segment in crate::playback::hls_master::subtitle_segments(&playlist.0)
                .iter()
                .take(5)
            {
                if let Some(body) = cached_segment(
                    &state
                        .ctx
                        .store,
                    &source,
                    segment,
                    &playlist.1,
                )
                .await
                    && let Some(mpegts) =
                        crate::playback::hls_master::timestamp_map_mpegts(
                            &String::from_utf8_lossy(&body),
                        )
                {
                    // MPEG-TS timestamps are 33-bit: back the map out modulo
                    // 2^33 rather than clamping at zero, which would happen
                    // whenever the first segment's map is near a wrap.
                    first_map =
                        Some((mpegts as i64 - elapsed).rem_euclid(1 << 33) as u64);
                    break;
                }
                elapsed += (segment.duration * 90_000.0) as i64;
            }
            crate::playback::hls_master::align_subtitle_playlist(
                &playlist.0,
                first_map,
                timeline.as_slice(),
                |video, subtitles| match subtitles {
                    Some(subtitles) => format!(
                        "segment/{video}.vtt?PlaySessionId={encoded_session}&Sub={}&Aligned=1",
                        subtitles
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                    None => format!(
                        "segment/{video}.vtt?PlaySessionId={encoded_session}&Aligned=1"
                    ),
                },
            )
        } else {
            None
        }
    } else {
        None
    };
    // Once a session has been served the aligned (video-sequence)
    // numbering, never switch it back to upstream numbering mid-session:
    // the sequence jump and path-semantics collision strand hls.js
    // subtitle fragments. Serve the last aligned playlist instead while
    // alignment is momentarily unavailable (cold timeline, upstream
    // churn); the segment route still resolves its Sub sequences
    // against the current upstream playlist.
    let aligned_key = format!("aligned-subs-playlist:{play_session_id}:{index}");
    let playlist = match aligned {
        Some(aligned) => {
            state
                .ctx
                .store
                .save_with_weight(
                    aligned_key,
                    aligned.clone(),
                    aligned.len() as u32,
                    // As long as a session can last: the entry is re-saved
                    // while alignment succeeds, and a long stretch of failures
                    // must not expire the numbering it protects.
                    std::time::Duration::from_secs(12 * 60 * 60),
                );
            aligned
        }
        None if source.is_live => {
            match state
                .ctx
                .store
                .get::<String>(aligned_key)
            {
                Some(last_aligned) => return Ok(Some((*last_aligned).clone())),
                None => {
                    // No video timeline to align to (or a recorded rendition): cut a
                    // live one to a recent window and keep upstream sequence numbers,
                    // so X-TIMESTAMP-MAP keeps its meaning.
                    let segment_uri = |sequence: u64| {
                        format!(
                            "segment/{sequence}.vtt?PlaySessionId={encoded_session}&Sub={sequence}"
                        )
                    };
                    crate::playback::hls_master::rewrite_subtitle_playlist_window(
                        &playlist.0,
                        crate::playback::hls_master::LIVE_SUBTITLE_WINDOW_SECS,
                        segment_uri,
                    )
                }
            }
        }
        None => {
            // Recorded rendition (live sessions without any aligned
            // playlist yet take the arm above): keep upstream sequence
            // numbers, so X-TIMESTAMP-MAP keeps its meaning.
            let segment_uri = |sequence: u64| {
                format!(
                    "segment/{sequence}.vtt?PlaySessionId={encoded_session}&Sub={sequence}"
                )
            };
            crate::playback::hls_master::rewrite_subtitle_playlist(
                &playlist.0,
                segment_uri,
            )
        }
    };
    Ok(Some(playlist))
}

/// One segment of a subtitle rendition.
///
/// `{_id}` is informational: the `PlaySessionId` query resolves the session
/// and its source.
///
/// `Sub` is the upstream segment sequence (always written by our playlist),
/// comma-separated when several fall in this slot — their cues are merged
/// onto the slot anchor. `Aligned=1` marks a URI whose path number is a
/// video sequence: its PTS then anchors `X-TIMESTAMP-MAP`, so hls.js places
/// the cues on the video timeline. Entries with no `Sub` are the aligned
/// playlist's empty slots and answer a valid, cue-less WebVTT segment.
#[get("/videos/{id}/subs/upstream/{index}/segment/{segment}")]
pub async fn subtitle_rendition_segment(
    State(state): State<AppState>,
    Path((_id, index, segment)): Path<(Uuid, i64, String)>,
    Query(q): Query<SubtitleSegmentQuery>,
) -> Result<impl IntoResponse> {
    let play_session_id = q
        .play_session_id
        .as_deref()
        .context_bad_request("PlaySessionId is required")?;
    state
        .ctx
        .sessions
        .ping(play_session_id);
    let video_sequence: u64 = strip_segment_extension(&segment)
        .parse()
        .context_not_found("segment not found")?;
    let (source, playlist) =
        rendition_playlist_with_retry(&state, index, play_session_id).await?;
    require_proxyable_playlist(&playlist.0)?;
    let subtitle_sequences: Vec<u64> = q
        .sub
        .as_deref()
        .map(|s| {
            s.split(',')
                .filter_map(|part| {
                    part.trim()
                        .parse()
                        .ok()
                })
                .collect()
        })
        .unwrap_or_default();
    let bodies = subtitle_segment_bodies(
        &state
            .ctx
            .store,
        &source,
        &playlist,
        &subtitle_sequences,
    )
    .await?;
    let anchor_pts = if q.aligned == Some(1) {
        video_timeline(
            &state,
            play_session_id,
            source.start_time_secs,
            &source.output_dir,
        )
        .await
        .and_then(|timeline| {
            timeline
                .iter()
                .find(|entry| entry.sequence == video_sequence)
                .map(|entry| entry.pts)
        })
        .filter(|pts| *pts >= 0)
        .map(|pts| pts as u64)
    } else {
        None
    };
    let body = subtitle_segment_body(&bodies, anchor_pts, source.segment_container);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/vtt; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .body(Body::from(body))
        .unwrap())
}

/// The readable bodies of a subtitle slot's upstream `sequences`, in order.
///
/// A sequence the upstream playlist no longer lists (the live window moved
/// past it) and a fragment the upstream answers 404/410 for are skipped: an
/// aligned playlist names them from an earlier snapshot, and a player must not
/// lose the whole rendition over one expired fragment. Any other fetch
/// failure is an error, so the client retries instead of silently losing
/// captions.
async fn subtitle_segment_bodies(
    store: &remux_utils::Store,
    source: &RenditionSource,
    playlist: &(String, url::Url),
    sequences: &[u64],
) -> Result<Vec<String>> {
    use crate::playback::hls_master;
    let segments = hls_master::subtitle_segments(&playlist.0);
    let mut bodies = Vec::with_capacity(sequences.len());
    for sequence in sequences {
        let Some(segment) = segments
            .iter()
            .find(|segment| segment.sequence == *sequence)
        else {
            // An aligned playlist names upstream sequences from an earlier
            // snapshot: one below the live window has scrolled out, and is
            // skipped like an expired fragment. A sequence the upstream never
            // listed is a bad request.
            if segments
                .first()
                .is_some_and(|first| *sequence >= first.sequence)
            {
                return Err(anyhow::anyhow!("segment not found")
                    .context_not_found("segment not found"));
            }
            debug!(sequence, "subtitle segment scrolled out upstream");
            continue;
        };
        let Some(body) = cached_segment(store, source, segment, &playlist.1).await
        else {
            return Err(anyhow::anyhow!("segment unavailable")
                .context_bad_gateway("segment unavailable"));
        };
        let body = String::from_utf8_lossy(&body);
        if !body
            .trim()
            .is_empty()
        {
            bodies.push(body.into_owned());
        }
    }
    Ok(bodies)
}

/// The WebVTT a rendition segment answers with, from the bodies read for its
/// slot (none when every listed fragment is gone) and the slot's video PTS
/// when the playlist was aligned and the timeline knows it.
fn subtitle_segment_body(
    bodies: &[String],
    anchor_pts: Option<u64>,
    container: SegmentContainer,
) -> String {
    use crate::playback::hls_master;
    match anchor_pts {
        Some(anchor) => {
            if bodies.len() > 1 {
                // Several upstream segments fall in this video slot: merge
                // their cues onto the slot's anchor instead of dropping all
                // but one.
                hls_master::merge_anchored_segments(bodies, anchor)
            } else if let Some(text) = bodies.first() {
                hls_master::anchor_timestamp_map(text, anchor)
            } else {
                hls_master::anchor_timestamp_map("WEBVTT\n\n", anchor)
            }
        }
        None => hls_master::rewrite_timestamp_map(
            bodies
                .first()
                .map_or("WEBVTT\n\n", String::as_str),
            container,
        ),
    }
}

/// Safari/iOS live TV endpoint: creates the transcode session and returns the
/// variant playlist directly so the player gets segment URLs without a
/// master→variant redirect.
///
/// Subtitle renditions are only advertised in the master (`master_hls_video`),
/// so a player that uses this endpoint gets no `EXT-X-MEDIA` entries. That is
/// the endpoint's point - a direct variant for players that cannot follow a
/// master - and adding renditions would mean serving a master here instead.
#[get("/videos/{id}/live.m3u8")]
pub async fn live_hls_video(
    State(state): State<AppState>,
    auth: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(mut q): Query<api::HlsVideoQuery>,
) -> Result<impl IntoResponse> {
    debug!("live_hls_video: item_id={}, q={:?}", id, q);
    let play_session_id = match create_hls_session(&state, &auth, id, &mut q).await? {
        HlsSessionResult::Transcode(_, play_session_id) => play_session_id,
        HlsSessionResult::Forbidden(detail) => {
            return Err(anyhow::anyhow!("Forbidden").context_forbidden(detail));
        }
    };
    q.play_session_id = Some(play_session_id);
    variant_hls_video_inner(state, q).await
}

/// Variant HLS playlist - alternate URL used by some clients.
#[get("/videos/{id}/main.m3u8")]
pub async fn variant_hls_video_alt(
    State(state): State<AppState>,
    Path(_id): Path<Uuid>,
    Query(q): Query<api::HlsVideoQuery>,
) -> Result<impl IntoResponse> {
    variant_hls_video_inner(state, q).await
}

/// Serves the variant (child) HLS playlist generated by the transcoding engine.
#[get("/videos/{id}/main/stream.m3u8")]
pub async fn variant_hls_video(
    State(state): State<AppState>,
    Path(_id): Path<Uuid>,
    Query(q): Query<api::HlsVideoQuery>,
) -> Result<impl IntoResponse> {
    variant_hls_video_inner(state, q).await
}

/// Segment route resolved from `/videos/{id}/main/stream.m3u8`, whose relative
/// `hls/{session}/{segment}` URIs land under `main/`.
#[get("/videos/{id}/main/hls/{play_session_id}/{segment_file}")]
pub async fn hls_main_session_segment(
    State(state): State<AppState>,
    Path((_id, play_session_id, segment_file)): Path<(Uuid, String, String)>,
    Query(q): Query<api::HlsVideoQuery>,
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse> {
    let segment_id = strip_segment_extension(&segment_file);
    hls_segment_inner(
        state,
        segment_id,
        Some(play_session_id),
        q,
        if_none_match(&headers),
    )
    .await
}

/// Returns the audio codec to use for browser-facing HLS transcoding.
///
/// Live IPTV sources often carry LATM-encoded AAC (see the large comment block
/// inside `create_hls_session`). HLS VOD sources use the same transport and
/// can carry that framing as well. Some source codecs can't be copied into the
/// segment container (see `SegmentContainer::can_copy_audio`, which
/// `build_hls_args` applies too). When any of those paths would copy audio,
/// encode it as AAC so ffmpeg emits compatible audio in the output segments.
/// The caller rejects that conversion when audio transcoding is forbidden.
fn resolve_hls_audio_codec(
    is_live: bool,
    input_container: Option<&remux_sdks::remux::VideoContainer>,
    source_audio_codec: Option<&str>,
    segment_container: SegmentContainer,
    requested: &CodecTarget,
    client_audio_codecs: Option<&[AudioCodec]>,
    copy_exceeds_channel_limit: bool,
) -> CodecTarget {
    let input_is_hls = input_container.is_some_and(|c| c.is_hls_input());
    if requested.is_copy()
        && (is_live
            || input_is_hls
            || !segment_container.can_copy_audio(source_audio_codec)
            || !client_accepts_audio(source_audio_codec, client_audio_codecs)
            || copy_exceeds_channel_limit)
    {
        CodecTarget::Transcode("aac".into())
    } else {
        requested.clone()
    }
}

/// The transcoding profile the client declared for HLS in the segment
/// container the session produces (`ts` or `mp4`), falling back to any HLS
/// profile. A non-HLS profile (e.g. progressive mkv) says nothing about what
/// the segments may carry, so none is used then.
fn hls_transcoding_profile(
    profile: &remux_sdks::remux::DeviceProfile,
    segment_container: SegmentContainer,
) -> Option<&remux_sdks::remux::TranscodingProfile> {
    use remux_sdks::remux::VideoContainer;
    let hls = || {
        profile
            .transcoding_profiles
            .iter()
            .filter(|p| {
                matches!(p.type_, Some(remux_sdks::remux::DlnaProfileType::Video))
                    && matches!(
                        p.protocol,
                        Some(remux_sdks::remux::TranscodingProtocol::Hls)
                    )
            })
    };
    hls()
        .find(|p| match (&p.container, segment_container) {
            (Some(VideoContainer::Ts), SegmentContainer::Ts) => true,
            (
                Some(VideoContainer::Mp4 | VideoContainer::M4v),
                SegmentContainer::Fmp4,
            ) => true,
            _ => false,
        })
        .or_else(|| hls().next())
}

/// Whether the client's transcoding profile lists the source audio codec, so it
/// can be copied into the segments. No list (or an empty one) means the client
/// declared no restriction, and a source without a codec is left alone. A codec
/// that cannot be recognised is not accepted when the client listed codecs.
pub(crate) fn client_accepts_audio(
    source_audio_codec: Option<&str>,
    client_audio_codecs: Option<&[AudioCodec]>,
) -> bool {
    let (Some(codec), Some(accepted)) = (
        source_audio_codec,
        client_audio_codecs.filter(|list| !list.is_empty()),
    ) else {
        return true;
    };
    // Against an explicit allowlist a codec we cannot name is not known to be
    // playable, so it is re-encoded rather than copied.
    codec
        .parse::<AudioCodec>()
        .is_ok_and(|codec| accepted.contains(&codec))
}

/// The `AudioChannels` limit a codec profile puts on `audio_codec`, if any.
fn hls_codec_channel_limit(
    profile: &remux_sdks::remux::DeviceProfile,
    audio_codec: &str,
) -> Option<i64> {
    use remux_sdks::remux::{
        CodecProfileType, ProfileConditionProperty, ProfileConditionType,
    };
    profile
        .codec_profiles
        .iter()
        .filter(|cp| {
            matches!(
                cp.type_,
                Some(CodecProfileType::VideoAudio | CodecProfileType::Audio)
            ) && cp
                .codec
                .as_ref()
                .is_none_or(|codecs| {
                    codecs.is_empty()
                        || codecs
                            .iter()
                            .any(|c| c.eq_ignore_ascii_case(audio_codec))
                })
        })
        .flat_map(|cp| {
            cp.conditions
                .iter()
        })
        .filter(|c| {
            matches!(c.property, Some(ProfileConditionProperty::AudioChannels))
                && matches!(
                    c.condition,
                    Some(
                        ProfileConditionType::LessThanEqual
                            | ProfileConditionType::Equals
                    )
                )
        })
        .filter_map(|c| {
            c.value
                .as_deref()
                .and_then(|v| {
                    v.trim()
                        .parse::<i64>()
                        .ok()
                })
        })
        .filter(|&v| v > 0)
        .min()
}

/// The most channels the client takes for audio the server re-encodes to
/// `audio_codec`: the transcoding profile's `MaxAudioChannels`, narrowed by any
/// `AudioChannels` limit in a codec profile that applies to that output codec.
/// `None` when the client declared no cap.
fn hls_client_max_channels(
    profile: &remux_sdks::remux::DeviceProfile,
    transcoding: Option<&remux_sdks::remux::TranscodingProfile>,
    audio_codec: &str,
) -> Option<i64> {
    let declared = transcoding.and_then(|p| p.max_audio_channels)?;
    Some(
        hls_codec_channel_limit(profile, audio_codec)
            .map_or(declared, |l| l.min(declared)),
    )
}

/// The lower of two optional caps; either alone when only one is declared.
fn min_cap(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The channel count re-encoded audio is capped at: the client's declared cap,
/// never more than 6 (multichannel AAC beyond 5.1, e.g. 6.1 from DTS-HD, fails
/// in browsers), and stereo when the client declared none.
fn hls_channel_cap(client_max_channels: Option<i64>) -> i64 {
    client_max_channels
        .filter(|&c| c > 0)
        .map_or(2, |c| c.min(6))
}

/// Channel count for audio the server re-encodes (`None` when it is copied).
/// Keeps the source layout up to the cap and never upmixes. When the source
/// layout is unknown it is stereo, or the cap if that is lower.
fn hls_audio_channels(
    audio_codec: &CodecTarget,
    source_channels: Option<i64>,
    client_max_channels: Option<i64>,
) -> Option<u32> {
    if audio_codec.is_copy() {
        return None;
    }
    let cap = hls_channel_cap(client_max_channels);
    let channels = source_channels
        .filter(|&c| c > 0)
        .map_or(2, |c| c.min(cap))
        .min(cap);
    Some(channels as u32)
}

/// Stops the session's transcode when `requested` names a different audio track
/// than the one it maps. Returns whether it was stopped.
async fn restart_on_audio_switch(
    sessions: &crate::playback_session::PlaybackSessionManager,
    play_session_id: &str,
    requested: Option<i32>,
) -> bool {
    let Some(existing) = sessions.get_transcode(play_session_id) else {
        return false;
    };
    let (session_audio, mapped_audio) = {
        let session = existing
            .read()
            .await;
        (session.audio_stream_index, session.source_audio_index)
    };
    if !audio_track_changed(session_audio, mapped_audio, requested) {
        return false;
    }
    debug!(
        play_session_id = %play_session_id,
        ?session_audio,
        ?requested,
        "audio track changed — stopping old transcode session and restarting"
    );
    sessions
        .stop_transcode(play_session_id)
        .await;
    true
}

/// Whether this session should carry HLS subtitle renditions, and
/// which rendition (if any) it marks `DEFAULT=YES`. Following
/// Jellyfin: renditions when the negotiated method is `Hls`
/// (explicitly requested or declared by the device profile), with
/// `DEFAULT` only then and only on the selected track. Remux's
/// analogue of Jellyfin's per-profile `EnableSubtitlesInManifest`
/// opt-in is the server-wide `enable_hls_subtitle_renditions`
/// EncodingOptions flag (default on): with it, a subtitle the user
/// selected in their client also triggers renditions, all
/// `DEFAULT=NO`, so players that never asked simply don't select
/// them. Never for live (rendition playlists are static VOD),
/// never alongside burn-in (the track is already in the picture),
/// never when disabled in EncodingOptions.
fn subtitle_rendition_plan(
    method_hls: bool,
    profile_hls: bool,
    selected: Option<i32>,
    burn_subtitle: bool,
    is_live: bool,
    enabled: bool,
) -> Option<Option<i32>> {
    if burn_subtitle || is_live || !enabled {
        return None;
    }
    if method_hls || profile_hls {
        return Some(selected);
    }
    // Manifest-triggered (see the doc comment): a subtitle the user
    // picked in their client is offered as a rendition too, but
    // nothing is marked default — the player picks.
    selected.map(|_| None)
}

/// Build renditions onto a live session that was created before
/// they were wanted (no subtitle selected at creation, say). The
/// snapshot is derived exactly like at creation — one media lookup
/// by the session's resolved source id — but applied in place:
/// renditions are sliced from the source tracks, independent of
/// ffmpeg's run, so gaining them must not cost a restart/rebuffer.
async fn gain_subtitle_renditions_in_place(
    state: &AppState,
    session: &Arc<tokio::sync::RwLock<TranscodeSession>>,
    auth: &auth::AuthSession,
    item_id: Uuid,
    q: &api::HlsVideoQuery,
    burn_subtitle: bool,
    client_profile: Option<&remux_sdks::remux::DeviceProfile>,
    encoding_opts: &api::EncodingOptions,
) {
    let (media_source_id, is_live, runtime_ticks) = {
        let session_read = session
            .read()
            .await;
        (
            session_read.media_source_id,
            session_read.is_live,
            session_read.runtime_ticks,
        )
    };
    let media = match db::Media::get_by_id(
        &state
            .ctx
            .db,
        &media_source_id,
    )
    .await
    {
        Ok(Some(media)) => media,
        _ => {
            // Nothing to build from; mark attempted so refetches
            // don't hammer the DB for a session that cannot gain
            // renditions this way.
            session
                .write()
                .await
                .subtitle_renditions_attempted = true;
            return;
        }
    };
    let (list, default, probe, attempted) = subtitle_renditions_for(
        state,
        &media,
        &auth
            .device
            .id,
        item_id,
        media_source_id,
        q,
        burn_subtitle,
        is_live,
        runtime_ticks,
        client_profile,
        encoding_opts,
    )
    .await;
    let mut session = session
        .write()
        .await;
    if session
        .subtitle_renditions
        .is_empty()
    {
        session.subtitle_renditions = list;
    }
    if session
        .subtitle_rendition_default
        .is_none()
    {
        session.subtitle_rendition_default = default;
    }
    if session
        .subtitle_probe
        .is_none()
    {
        session.subtitle_probe = probe;
    }
    session.subtitle_renditions_attempted =
        session.subtitle_renditions_attempted || attempted;
}

/// A selection change on a session that already carries renditions
/// needs no transcode restart: renditions are sliced from the
/// source tracks, not from ffmpeg's run. Only the stored selection
/// (and with it the master's `DEFAULT` marking) moves.
async fn update_subtitle_rendition_selection(
    session: &Arc<tokio::sync::RwLock<TranscodeSession>>,
    explicit_hls: bool,
    selected: Option<i32>,
    raw_index: Option<i32>,
    renditions_enabled: bool,
) {
    // Fast path: most master refetches change no rendition state
    // (no renditions yet, or an index-less refetch, which never
    // clobbers the selection) — don't take the write lock for them.
    {
        let session_read = session
            .read()
            .await;
        let nothing_to_do = session_read
            .subtitle_renditions
            .is_empty()
            || (raw_index.is_none()
                && renditions_enabled
                && !session_read.burn_subtitle
                && !session_read.is_live);
        if nothing_to_do {
            return;
        }
    }
    let mut session = session
        .write()
        .await;
    if !renditions_enabled {
        // The operator kill-switch wins mid-session too: drop the
        // renditions so the next master fetch stops advertising them.
        session
            .subtitle_renditions
            .clear();
        session.subtitle_rendition_default = None;
        return;
    }
    if session
        .subtitle_renditions
        .is_empty()
    {
        return;
    }
    // Defensive: burn-in and live sessions never carry renditions
    // (creation enforces it, and a burn change restarts above), but
    // never let a selection update resurrect a DEFAULT on one.
    if session.burn_subtitle || session.is_live {
        session.subtitle_rendition_default = None;
        return;
    }
    // A refetch that omits the index (clients rebuild URLs in
    // various shapes) must not clobber an existing selection.
    if raw_index.is_none() {
        return;
    }
    session.subtitle_stream_index = raw_index;
    session.subtitle_rendition_default = if explicit_hls { selected } else { None };
}

fn rendition_title(candidates: &[Option<&str>], fallback: String) -> String {
    candidates
        .iter()
        .flatten()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or(fallback)
}

fn is_image_subtitle_filename(path: &str) -> bool {
    crate::conversions::path_looks_like_image_subtitle(path)
}

/// The subtitle renditions a new session offers: every text track
/// that can be sliced into WebVTT segments — embedded tracks via
/// the extraction cache (only where extraction is allowed), add-on
/// sidecar routes saved at PlaybackInfo time, and probe-present
/// external tracks as a fallback. Image tracks are excluded
/// (Jellyfin excludes them from renditions too; they burn or drop).
/// Returns the renditions, the `DEFAULT` stream index, and the
/// probe snapshot embedded renditions extract from.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn subtitle_renditions_for(
    state: &AppState,
    media: &db::Media,
    device_id: &str,
    item_id: Uuid,
    media_source_id: Uuid,
    q: &api::HlsVideoQuery,
    burn_subtitle: bool,
    is_live: bool,
    runtime_ticks: i64,
    client_profile: Option<&remux_sdks::remux::DeviceProfile>,
    encoding_opts: &api::EncodingOptions,
) -> (
    Vec<Arc<SubtitleRendition>>,
    Option<i32>,
    Option<Arc<api::MediaSourceInfo>>,
    bool,
) {
    // Rendition playlists are static VOD over the runtime (Jellyfin
    // throws for runtime <= 0 the same way); without a runtime there
    // is nothing to segment over — and no later rebuild can fix
    // that for this session, so it counts as attempted.
    if runtime_ticks <= 0 {
        return (Vec::new(), None, None, true);
    }
    let selected = q
        .subtitle_stream_index
        .filter(|&index| index >= 0);
    let method_hls = q.subtitle_method == Some(api::SubtitleDeliveryMethod::Hls);
    let profile_hls = crate::device_profile::profile_declares_subtitle_codec(
        client_profile,
        &crate::device_profile::SubtitleCodec::WebVtt,
        Some(api::SubtitleDeliveryMethod::Hls),
    );
    let Some(default_index) = subtitle_rendition_plan(
        method_hls,
        profile_hls,
        selected,
        burn_subtitle,
        is_live,
        encoding_opts
            .enable_hls_subtitle_renditions
            .unwrap_or(true),
    ) else {
        // No plan wanted renditions at creation: not attempted, so a
        // later request that does want them may rebuild this session
        // exactly once (see the rebuild gate in create_hls_session).
        return (Vec::new(), None, None, false);
    };

    let probe = media
        .probe_data
        .as_ref();
    let mut renditions: Vec<Arc<SubtitleRendition>> = Vec::new();
    let mut seen: Vec<i32> = Vec::new();
    let mut has_embedded = false;

    // The extraction allowance is a DB lookup; only pay it when an
    // embedded text track could actually use it.
    let has_embedded_text = probe.is_some_and(|probe| {
        probe
            .media_streams
            .iter()
            .any(|stream| {
                matches!(stream.type_, api::MediaStreamType::Subtitle)
                    && !stream.is_external
                    && stream.is_text_subtitle_stream()
            })
    });
    let extraction_allowed = has_embedded_text
        && media
            .allows_subtitle_extraction(
                &state
                    .ctx
                    .db,
            )
            .await;
    if let (Some(probe), true) = (probe, extraction_allowed) {
        for stream in &probe.media_streams {
            if !matches!(stream.type_, api::MediaStreamType::Subtitle)
                || stream.is_external
                || !stream.is_text_subtitle_stream()
            {
                continue;
            }
            let stream_index = stream.index as i32;
            if seen.contains(&stream_index) {
                debug!(
                    stream_index,
                    "subtitle rendition skipped: duplicate stream index in snapshot"
                );
                continue;
            }
            seen.push(stream_index);
            has_embedded = true;
            renditions.push(Arc::new(SubtitleRendition {
                stream_index,
                language: stream
                    .language
                    .clone(),
                title: rendition_title(
                    &[
                        stream
                            .display_title
                            .as_deref(),
                        stream
                            .title
                            .as_deref(),
                        stream
                            .language
                            .as_deref(),
                    ],
                    format!("Subtitle {}", stream.index),
                ),
                is_forced: stream.is_forced
                    || api::MediaStream::title_marks_forced(
                        stream
                            .title
                            .as_deref()
                            .unwrap_or(""),
                    ),
                source: SubtitleRenditionSource::Embedded {
                    stream_index: stream.index,
                },
                cues: tokio::sync::OnceCell::new(),
                cues_failed_at: tokio::sync::Mutex::new(None),
                cues_load_lock: tokio::sync::Mutex::new(()),
            }));
        }
    }

    // Add-on externals: the routes PlaybackInfo saved for this
    // device/item/source name their advertised indices and fetch
    // descriptors. Loaded here so rendition segments resolve cues
    // without re-running PlaybackInfo's injection.
    // PlaybackInfo persists routes under the delivery source id, the
    // final advertised source id, and the effective stream id; the
    // session resolved the effective id, the URL may carry the
    // advertised one, and auto-play may have rewritten it to the
    // item id. Try each key in that order — the first hit wins, and
    // a saved empty set is authoritative for its key.
    let mut route_candidates = vec![media_source_id, item_id];
    if let Some(qid) = q.media_source_id {
        route_candidates.push(qid);
    }
    let mut routes = None;
    for candidate in route_candidates {
        if let Some(found) = crate::api::subtitles::load_sidecar_subtitle_routes(
            &state.ctx, device_id, item_id, candidate,
        ) {
            routes = Some(found);
            break;
        }
    }
    if let Some(routes) = &routes {
        for route in routes.iter() {
            let Some(descriptor) = &route
                .subtitle
                .url
            else {
                continue;
            };
            let filename = route
                .subtitle
                .filename
                .as_deref()
                .unwrap_or("");
            // A sidecar can be an image format with no filename (the URL
            // path carries the extension): checking only `filename` would
            // feed a `.sup` to the text parser, which yields no cues at all.
            let url_path = match descriptor {
                crate::stream::StreamDescriptor::Http { url, .. } => Some(url.as_str()),
                _ => None,
            };
            if is_image_subtitle_filename(filename)
                || url_path.is_some_and(is_image_subtitle_filename)
            {
                continue;
            }
            let stream_index = route.index as i32;
            if seen.contains(&stream_index) {
                debug!(
                    stream_index,
                    "subtitle rendition skipped: duplicate stream index in snapshot"
                );
                continue;
            }
            seen.push(stream_index);
            let stem = filename
                .rsplit('/')
                .next()
                .and_then(|name| {
                    name.rsplit_once('.')
                        .map(|(stem, _)| stem)
                })
                .unwrap_or("");
            renditions.push(Arc::new(SubtitleRendition {
                stream_index,
                language: route
                    .subtitle
                    .lang
                    .clone(),
                title: rendition_title(
                    &[
                        Some(stem),
                        route
                            .subtitle
                            .lang
                            .as_deref(),
                    ],
                    format!("Subtitle {stream_index}"),
                ),
                is_forced: route
                    .subtitle
                    .is_forced,
                source: SubtitleRenditionSource::External(descriptor.clone()),
                cues: tokio::sync::OnceCell::new(),
                cues_failed_at: tokio::sync::Mutex::new(None),
                cues_load_lock: tokio::sync::Mutex::new(()),
            }));
        }
    } else if let Some(probe) = probe {
        // No saved routes (no PlaybackInfo ran for this device):
        // probe-present external tracks still qualify.
        for stream in &probe.media_streams {
            if !matches!(stream.type_, api::MediaStreamType::Subtitle)
                || !stream.is_external
                || !stream.is_text_subtitle_stream()
            {
                continue;
            }
            let Some(path) = &stream.path else {
                continue;
            };
            let stream_index = stream.index as i32;
            if seen.contains(&stream_index) {
                debug!(
                    stream_index,
                    "subtitle rendition skipped: duplicate stream index in snapshot"
                );
                continue;
            }
            seen.push(stream_index);
            // A stored probe path is server-trusted data, but a
            // filesystem path only qualifies as a sidecar when its
            // extension says text — the same vetting the local
            // sidecar discovery applies. Remote URLs are sniffed by
            // content at parse time instead.
            let descriptor =
                if path.starts_with("http://") || path.starts_with("https://") {
                    crate::stream::StreamDescriptor::http(path.clone())
                } else {
                    let ext = path
                        .rsplit('.')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !matches!(
                        ext.as_str(),
                        "srt"
                            | "vtt"
                            | "webvtt"
                            | "ass"
                            | "ssa"
                            | "ttml"
                            | "subrip"
                            | "tx3g"
                            | "mov_text"
                    ) {
                        continue;
                    }
                    crate::stream::StreamDescriptor::Local(
                        path.clone()
                            .into(),
                    )
                };
            renditions.push(Arc::new(SubtitleRendition {
                stream_index,
                language: stream
                    .language
                    .clone(),
                title: rendition_title(
                    &[
                        stream
                            .display_title
                            .as_deref(),
                        stream
                            .title
                            .as_deref(),
                        stream
                            .language
                            .as_deref(),
                    ],
                    format!("Subtitle {}", stream.index),
                ),
                is_forced: stream.is_forced
                    || api::MediaStream::title_marks_forced(
                        stream
                            .title
                            .as_deref()
                            .unwrap_or(""),
                    ),
                source: SubtitleRenditionSource::External(descriptor),
                cues: tokio::sync::OnceCell::new(),
                cues_failed_at: tokio::sync::Mutex::new(None),
                cues_load_lock: tokio::sync::Mutex::new(()),
            }));
        }
    }

    if renditions.is_empty() {
        return (Vec::new(), None, None, true);
    }
    let probe_arc = has_embedded
        .then(|| {
            media
                .probe_data
                .clone()
                .map(Arc::new)
        })
        .flatten();
    (renditions, default_index, probe_arc, true)
}

/// Stops the session's transcode when the burned-in subtitle differs from the
/// one it was started with. Returns whether it was stopped.
async fn restart_on_subtitle_change(
    sessions: &crate::playback_session::PlaybackSessionManager,
    play_session_id: &str,
    burn_subtitle: bool,
    requested: Option<i32>,
) -> bool {
    let Some(existing) = sessions.get_transcode(play_session_id) else {
        return false;
    };
    let (session_burn, session_index, requested_is_rendition) = {
        let session = existing
            .read()
            .await;
        let requested_is_rendition = requested.is_some_and(|index| {
            session
                .subtitle_renditions
                .iter()
                .any(|rendition| rendition.stream_index == index)
        });
        (
            session.burn_subtitle,
            session.subtitle_stream_index,
            requested_is_rendition,
        )
    };
    // An HLS rendition is delivered by the manifest, never mapped into the
    // transcode, so the create path stores a suppressed burn for it (see
    // `is_hls_subtitle` below). Suppress it here the same way: comparing the
    // unsuppressed request against the stored value made every master
    // refetch look like a subtitle change and restart the transcode.
    let burn_subtitle = burn_subtitle && !requested_is_rendition;
    if !burned_subtitle_changed(session_burn, session_index, burn_subtitle, requested) {
        return false;
    }
    debug!(
        play_session_id = %play_session_id,
        ?session_index,
        ?requested,
        "burned-in subtitle changed — stopping old transcode session and restarting"
    );
    sessions
        .stop_transcode(play_session_id)
        .await;
    true
}

/// What a transcode burns in: the track when subtitles are burned, otherwise
/// nothing, whatever index the client happens to name.
fn burned_subtitle_changed(
    session_burn: bool,
    session_index: Option<i32>,
    requested_burn: bool,
    requested_index: Option<i32>,
) -> bool {
    let burned = |burn: bool, index: Option<i32>| burn.then_some(index);
    burned(session_burn, session_index) != burned(requested_burn, requested_index)
}

/// A request for an existing play session names a different audio track than
/// the one the session was started with (the client switched tracks).
/// A session started without a named track maps the source's default one, so
/// naming that track later is not a switch.
fn audio_track_changed(
    session_index: Option<i32>,
    mapped_index: Option<i32>,
    requested: Option<i32>,
) -> bool {
    requested.is_some_and(|r| r >= 0) && session_index.or(mapped_index) != requested
}

/// Whether a subtitle should be burned into the video, which requires a video
/// re-encode.
///
/// A `copy` request means copy: honouring `SubtitleMethod=Encode` there turns
/// the original streams into a full transcode, and an AirPlay or HTML5 client
/// that asked for the original streams has a receiver with nothing it can play.
/// `build_hls_args` and `build_progressive_args` already ignore
/// `burn_subtitle` for a copy video for the same reason, so only allow it when
/// the client asked for an encode.
pub(crate) fn burn_subtitle_requested(video_codec: &str, client_asked: bool) -> bool {
    client_asked && !video_codec.eq_ignore_ascii_case("copy")
}

fn should_serve_ffmpeg_variant_playlist(
    is_live: bool,
    _use_fmp4: bool,
    _start_time_secs: u32,
) -> bool {
    is_live
}

/// Whether a missing segment means ffmpeg must (re)start there, the way
/// Jellyfin does: the first request starts the transcode, a request behind the
/// current position or more than `24 / segment_length` ahead restarts it, and
/// anything else waits for the running one.
fn transcode_needs_restart(
    is_live: bool,
    state: &TranscodeState,
    current_idx: Option<u32>,
    run_start_idx: u32,
    requested_idx: u32,
    segment_length: u32,
) -> bool {
    match current_idx {
        // Nothing on disk yet. A recorded session that has never started is
        // `Starting`; a running one is still buffering its first segment,
        // `run_start_idx`. A request outside what that run will write restarts
        // it there: Safari asks for segment 0 before seeking, even when the
        // playlist request started an fMP4 run at the resume position, and
        // waiting would hold it until the player gives up.
        None => {
            if is_live {
                matches!(state, TranscodeState::Error(_) | TranscodeState::Complete)
            } else {
                !matches!(state, TranscodeState::Running)
                    || requested_idx < run_start_idx
                    || requested_idx - run_start_idx > 24 / segment_length.max(1)
            }
        }
        Some(cur) if !is_live && requested_idx < cur => true, // seeking backward
        Some(cur)
            if !is_live
                && requested_idx.saturating_sub(cur) > 24 / segment_length.max(1) =>
        {
            true
        } // too far ahead
        _ => false, // within range — just wait for ffmpeg
    }
}

async fn variant_hls_video_inner(
    state: AppState,
    q: api::HlsVideoQuery,
) -> Result<impl IntoResponse> {
    let play_session_id = q
        .play_session_id
        .context_not_found("PlaySessionId is required")?;

    let session = state
        .ctx
        .sessions
        .get_transcode(&play_session_id)
        .context_not_found("transcode session not found")?;

    // Keep the session alive.
    state
        .ctx
        .sessions
        .ping(&play_session_id);

    let session_read = session
        .read()
        .await;
    let is_live = session_read.is_live;
    let use_fmp4 = session_read.use_fmp4();
    let playlist_path = session_read.variant_playlist_path();
    let psid = session_read
        .id
        .clone();

    // For live streams, fMP4 sessions, and resumed TS-HLS sessions we must
    // serve the ffmpeg-written playlist:
    // - live streams need FFmpeg's EVENT playlist
    // - fMP4 segments snap to keyframe boundaries, so actual durations differ
    //   from the target and the playlist must reflect the real segment timing
    // - resumed TS-HLS sessions start ffmpeg at a non-zero segment number; a
    //   synthetic zero-based playlist would point clients at segment_00000 even
    //   though ffmpeg is writing segment_{start_number}.ts
    if should_serve_ffmpeg_variant_playlist(
        is_live,
        use_fmp4,
        session_read.start_time_secs,
    ) {
        drop(session_read);
        // For live streams, serve FFmpeg's EVENT playlist directly.
        // For fMP4 VOD, also use ffmpeg's playlist because fMP4 segments snap to
        // keyframe boundaries so actual durations differ from our target.
        // For resumed TS-HLS sessions, ffmpeg's playlist carries the correct
        // non-zero MEDIA-SEQUENCE and segment filenames after -start_number.
        // Poll until ffmpeg has written at least the first segment entry.
        let content = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(&playlist_path).await {
                    if text.contains("#EXTINF") {
                        return text;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for the first HLS segment"))?;

        // For non-live VOD sessions: once ffmpeg finishes it appends
        // #EXT-X-ENDLIST and the playlist type stays as EVENT. Upgrade
        // EVENT→VOD so hls.js treats the stream as a completed VOD rather than
        // a live feed; leave live streams untouched.
        let is_complete = !is_live && content.contains("#EXT-X-ENDLIST");

        // Scope each segment URL to the playback session, matching Jellyfin's
        // HLS URL shape. This keeps session lookup out of query-string
        // rewriting, which is important for browser HLS clients.
        let content = content
            .lines()
            .map(|line| {
                if !line.starts_with('#')
                    && (line.ends_with(".ts") || line.ends_with(".m4s"))
                {
                    format!("hls/{}/{}", psid, line)
                } else if line.starts_with("#EXT-X-MAP:")
                    && line.contains("\"init.mp4\"")
                {
                    // Scope the fMP4 init segment to the playback session too.
                    line.replace("\"init.mp4\"", &format!("\"hls/{}/init.mp4\"", psid))
                } else if is_complete && line == "#EXT-X-PLAYLIST-TYPE:EVENT" {
                    "#EXT-X-PLAYLIST-TYPE:VOD".to_string()
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/vnd.apple.mpegurl")
            .header("Cache-Control", "no-cache, no-store")
            .body(Body::from(content))
            .unwrap());
    }

    debug!(
        runtime_ticks = session_read.runtime_ticks,
        segment_length = session_read.segment_length,
        play_session_id = %play_session_id,
        "Generating VOD variant playlist"
    );
    let content = crate::playback::engine::generate_variant_playlist(
        &session_read,
        "", // no extra query string needed
    );

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/vnd.apple.mpegurl")
        .header("Cache-Control", "no-cache, no-store")
        .body(Body::from(content))
        .unwrap())
}

/// Serves individual HLS segment files.
/// Captures the full segment filename (e.g. "segment_00001.ts") and strips the extension.
#[get("/videos/{id}/main/{segment_file}")]
pub async fn hls_segment(
    State(state): State<AppState>,
    Path((_id, segment_file)): Path<(Uuid, String)>,
    Query(q): Query<api::HlsVideoQuery>,
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse> {
    let segment_id = strip_segment_extension(&segment_file);
    hls_segment_inner(state, segment_id, None, q, if_none_match(&headers)).await
}

/// Segment route at the same level as main.m3u8 — browsers resolve bare
/// segment filenames relative to the variant playlist URL.
#[get("/videos/{id}/{segment_file}")]
pub async fn hls_segment_flat(
    State(state): State<AppState>,
    Path((_id, segment_file)): Path<(Uuid, String)>,
    Query(q): Query<api::HlsVideoQuery>,
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse> {
    let segment_id = strip_segment_extension(&segment_file);
    hls_segment_inner(state, segment_id, None, q, if_none_match(&headers)).await
}

/// Jellyfin-style HLS segment route with the playback session in the path.
#[get("/videos/{id}/hls/{play_session_id}/{segment_file}")]
pub async fn hls_session_segment(
    State(state): State<AppState>,
    Path((_id, play_session_id, segment_file)): Path<(Uuid, String, String)>,
    Query(q): Query<api::HlsVideoQuery>,
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse> {
    let segment_id = strip_segment_extension(&segment_file);
    hls_segment_inner(
        state,
        segment_id,
        Some(play_session_id),
        q,
        if_none_match(&headers),
    )
    .await
}

/// Jellyfin-compatible HLS segment route: /Videos/{id}/hls1/{playlistId}/{segmentFile}
#[get("/videos/{id}/hls1/{playlist_id}/{segment_file}")]
pub async fn hls1_segment(
    State(state): State<AppState>,
    Path((_id, _playlist_id, segment_file)): Path<(Uuid, String, String)>,
    Query(q): Query<api::HlsVideoQuery>,
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse> {
    let segment_id = strip_segment_extension(&segment_file);
    hls_segment_inner(state, segment_id, None, q, if_none_match(&headers)).await
}

fn not_found_response() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::from("not found"))
        .unwrap()
}

/// A valid, cue-less WebVTT segment: what a rendition answers when the
/// fragment its playlist listed has scrolled out of the live window. A 404
/// there makes a player drop the whole rendition; an empty segment keeps it.
fn empty_vtt_response() -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/vtt; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .body(Body::from("WEBVTT\n\n"))
        .unwrap()
}

/// The transcode session a subtitle rendition request belongs to,
/// by the PlaySessionId capability in the query — same credential
/// model as the segment routes, which also carry no auth.
fn subtitle_session(
    state: &AppState,
    q: &api::HlsVideoQuery,
) -> Option<(String, Arc<tokio::sync::RwLock<TranscodeSession>>)> {
    let psid = q
        .play_session_id
        .as_ref()?;
    state
        .ctx
        .sessions
        .get_transcode(psid)
        .map(|session| (psid.clone(), session))
}

/// The rendition snapshot of a DirectPlay HLS session served through remux,
/// by the same PlaySessionId capability (no transcode exists there).
fn upstream_rendition_session(
    state: &AppState,
    q: &api::HlsVideoQuery,
) -> Option<std::sync::Arc<crate::playback::session::UpstreamRenditionSession>> {
    let psid = q
        .play_session_id
        .as_ref()?;
    let key = crate::store_keys::upstream_renditions(psid);
    let session = state
        .ctx
        .store
        .get::<crate::playback::session::UpstreamRenditionSession>(key.clone())?;
    // The play session is pinged for as long as it is used, but its store entry
    // had a fixed TTL: a long session would lose its rendition snapshot
    // mid-playback. Re-save the same shared value on every read to keep it
    // alive (no copy: `save_arc_with_weight` stores the Arc).
    state
        .ctx
        .store
        .save_arc_with_weight(
            key,
            session.clone(),
            1,
            std::time::Duration::from_secs(12 * 60 * 60),
        );
    Some(session)
}

/// HLS subtitle rendition playlist for one of the session's tracks
/// (Jellyfin precedent: static 30s WebVTT segments over the whole
/// runtime; see `engine::generate_subtitle_playlist`).
///
/// `{id}` is informational: the `PlaySessionId` query resolves the session
/// and its source, so the path item is not looked up.
#[get("/videos/{id}/subs/{ordinal}/subtitles.m3u8")]
pub async fn hls_subtitle_playlist(
    State(state): State<AppState>,
    Path((_id, ordinal)): Path<(Uuid, usize)>,
    Query(q): Query<api::HlsVideoQuery>,
) -> Result<Response<Body>> {
    let playlist = if let Some((psid, session)) = subtitle_session(&state, &q) {
        state
            .ctx
            .sessions
            .ping(&psid);
        let session_read = session
            .read()
            .await;
        crate::playback::engine::generate_subtitle_playlist(&session_read, ordinal)
    } else if let Some(upstream) = upstream_rendition_session(&state, &q) {
        let psid = q
            .play_session_id
            .as_deref()
            .unwrap_or_default();
        if upstream.is_live {
            // A live rendition playlist mirrors the upstream window: the
            // receiver follows the same media sequence as the video, and
            // each VTT segment is sliced on request. An ordinal the session
            // never advertised has no playlist; serving one would point at
            // segments that all 404.
            if ordinal
                >= upstream
                    .renditions
                    .len()
            {
                None
            } else {
                match fetch_live_playlist(&upstream).await {
                    Some(playlist) => {
                        let mut timeline = upstream
                            .live_timeline
                            .lock()
                            .await;
                        timeline.update(&playlist);
                        Some(crate::playback::hls_playlist::rendition_playlist(
                            &playlist, psid,
                        ))
                    }
                    None => None,
                }
            }
        } else {
            crate::playback::engine::generate_subtitle_playlist_for(
                upstream.runtime_ticks,
                upstream
                    .renditions
                    .len(),
                ordinal,
                psid,
            )
        }
    } else {
        None
    };
    match playlist {
        Some(body) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/vnd.apple.mpegurl")
            .header("Cache-Control", "no-cache, no-store")
            .body(Body::from(body))
            .unwrap()),
        None => Ok(not_found_response()),
    }
}

/// The playlist of one rendition the source's HLS master advertised, proxied
/// from upstream. Its own namespace (`subs/upstream/{index}`) keeps the
/// upstream stream index disjoint from the generated rendition ordinal of
/// `/subs/{ordinal}/...`.
#[get("/videos/{id}/subs/upstream/{index}/subtitles.m3u8")]
pub async fn hls_upstream_subtitle_playlist(
    State(state): State<AppState>,
    Path((_id, index)): Path<(Uuid, i64)>,
    Query(q): Query<api::HlsVideoQuery>,
) -> Result<Response<Body>> {
    let Some(psid) = q
        .play_session_id
        .as_deref()
    else {
        return Ok(not_found_response());
    };
    match upstream_subtitle_playlist_proxy(&state, index, psid).await? {
        Some(body) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/vnd.apple.mpegurl")
            .header("Cache-Control", "no-cache, no-store")
            .body(Body::from(body))
            .unwrap()),
        None => Ok(not_found_response()),
    }
}

/// One WebVTT rendition segment: the cues overlapping this
/// segment's window of the source timeline (see
/// `conversions`/`api::subtitles::render_vtt_segment` for the
/// slicing rules and timestamp-map semantics).
#[get("/videos/{id}/subs/{ordinal}/{segment_file}")]
pub async fn hls_subtitle_segment(
    State(state): State<AppState>,
    Path((_id, ordinal, segment_file)): Path<(Uuid, usize, String)>,
    Query(q): Query<api::HlsVideoQuery>,
) -> Result<Response<Body>> {
    let Some((psid, session)) = subtitle_session(&state, &q) else {
        return upstream_hls_subtitle_segment(&state, &q, ordinal, &segment_file).await;
    };
    state
        .ctx
        .sessions
        .ping(&psid);
    let Some(index) = parse_subtitle_segment_file(&segment_file) else {
        return Ok(not_found_response());
    };
    // Clone everything the handler needs out of the session lock:
    // cue loading and timestamp probing await, and must not hold it.
    let (
        rendition,
        probe,
        input_url,
        item_id,
        media_source_id,
        runtime_ticks,
        segment_length,
        use_fmp4,
        output_dir,
        _start_time_secs,
        offset_cache,
        probe_lock,
        playlist_cache,
    ) = {
        let session_read = session
            .read()
            .await;
        let Some(rendition) = session_read
            .subtitle_renditions
            .get(ordinal)
            .cloned()
        else {
            return Ok(not_found_response());
        };
        (
            rendition,
            session_read
                .subtitle_probe
                .clone(),
            session_read
                .input_url
                .clone(),
            session_read.item_id,
            session_read.media_source_id,
            session_read.runtime_ticks,
            session_read.segment_length,
            session_read.use_fmp4(),
            session_read
                .output_dir
                .clone(),
            session_read.start_time_secs,
            session_read
                .subtitle_offset_cache
                .clone(),
            session_read
                .subtitle_probe_lock
                .clone(),
            session_read
                .subtitle_playlist_cache
                .clone(),
        )
    };
    let Some((window_start_ticks, window_end_ticks)) =
        crate::playback::engine::subtitle_segment_window(runtime_ticks, index)
    else {
        return Ok(not_found_response());
    };
    let cues = match load_rendition_cues(
        &state,
        &rendition,
        probe.as_deref(),
        &input_url,
        item_id,
        media_source_id,
    )
    .await
    {
        Ok(cues) => cues,
        Err(error) => {
            warn!(%error, item_id = %item_id, stream_index = rendition.stream_index, "subtitle rendition unavailable");
            return Ok(not_found_response());
        }
    };
    // A seek restart during the cue load above starts a new run
    // under the same session; key the offset by the run that is
    // current now, not the one snapshotted before the load.
    let start_time_secs = session
        .read()
        .await
        .start_time_secs;
    let offset = rendition_timestamp_map_offset(
        &offset_cache,
        &probe_lock,
        &playlist_cache,
        &output_dir,
        use_fmp4,
        segment_length,
        start_time_secs,
        window_start_ticks,
    )
    .await;
    let body = crate::api::subtitles::render_vtt_segment(
        &cues,
        window_start_ticks / 10_000,
        window_end_ticks / 10_000,
        offset,
    );
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/vtt; charset=utf-8")
        // Segment bytes can change across seek restarts (a new
        // timestamp map under the same URL), like A/V segments: never
        // let a cache pin a stale or fallback-offset segment.
        .header("Cache-Control", "no-cache")
        .body(Body::from(body))
        .unwrap())
}

/// A rendition segment for a DirectPlay HLS session served through remux:
/// no ffmpeg runs, so the timestamp anchor is the nominal window start plus
/// the MPEG-TS mux delay (exact for fMP4 upstreams) instead of a probe of
/// local segments.
async fn upstream_hls_subtitle_segment(
    state: &AppState,
    q: &api::HlsVideoQuery,
    ordinal: usize,
    segment_file: &str,
) -> Result<Response<Body>> {
    let Some(upstream) = upstream_rendition_session(state, q) else {
        return Ok(not_found_response());
    };
    let Some(rendition) = upstream
        .renditions
        .get(ordinal)
        .cloned()
    else {
        return Ok(not_found_response());
    };
    let fmp4 = upstream
        .probe
        .as_ref()
        .and_then(|probe| {
            probe
                .container
                .as_ref()
        })
        .is_some_and(|container| {
            matches!(
                container,
                api::VideoContainer::Mp4 | api::VideoContainer::M4v
            )
        });
    // Window in milliseconds of the source timeline, and the matching
    // MPEGTS anchor for the rendition's X-TIMESTAMP-MAP.
    let (window_start_ms, window_end_ms, offset) = if upstream.is_live {
        let Some(segment) = parse_live_subtitle_segment_file(segment_file) else {
            return Ok(not_found_response());
        };
        let Some((start, end)) = live_segment_window(&upstream, segment).await else {
            // The playlist listed this fragment a moment ago and the live
            // window has moved past it: answer a valid empty segment instead
            // of a 404 that drops the rendition.
            return Ok(empty_vtt_response());
        };
        let start_ticks = (start * 10_000_000.0) as i64;
        let window_start_ms = (start * 1000.0) as i64;
        (
            window_start_ms,
            (end * 1000.0) as i64,
            // The upstream segment's own map is the exact caption-to-video
            // relation; the nominal window start only approximates it.
            upstream_segment_map_offset(state, &rendition, window_start_ms)
                .await
                .unwrap_or_else(|| upstream_timestamp_map_offset(start_ticks, fmp4)),
        )
    } else {
        let Some(index) = parse_subtitle_segment_file(segment_file) else {
            return Ok(not_found_response());
        };
        let Some((start_ticks, end_ticks)) =
            crate::playback::engine::subtitle_segment_window(
                upstream.runtime_ticks,
                index,
            )
        else {
            return Ok(not_found_response());
        };
        let window_start_ms = start_ticks / 10_000;
        (
            window_start_ms,
            end_ticks / 10_000,
            upstream_segment_map_offset(state, &rendition, window_start_ms)
                .await
                .unwrap_or_else(|| upstream_timestamp_map_offset(start_ticks, fmp4)),
        )
    };
    let cues = match load_rendition_cues(
        state,
        &rendition,
        upstream
            .probe
            .as_deref(),
        &upstream.input_url,
        upstream.item_id,
        upstream.media_source_id,
    )
    .await
    {
        Ok(cues) => cues,
        Err(error) => {
            warn!(%error, item_id = %upstream.item_id, stream_index = rendition.stream_index, "subtitle rendition unavailable");
            return Ok(not_found_response());
        }
    };
    let body = crate::api::subtitles::render_vtt_segment(
        &cues,
        window_start_ms,
        window_end_ms,
        offset,
    );
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/vtt; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .body(Body::from(body))
        .unwrap())
}

/// The offset `render_vtt_segment` expects, read from a VTT body's own
/// `X-TIMESTAMP-MAP`: `MPEGTS + (window_start - LOCAL) * 90`, in 90 kHz ticks.
///
/// A cue at body-local time `t` is really at `MPEGTS + (t - LOCAL)` on the
/// video timeline; rendering it rebased to the window with `offset` displays
/// it at `offset + (t - window_start)`, so solving for `offset` preserves the
/// body's own timing. `None` when the body carries no usable map.
fn offset_from_body_map(body: &str, window_start_ms: i64) -> Option<i64> {
    let (mpegts, local) = body
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("X-TIMESTAMP-MAP=")
                .map(crate::playback::hls_master::parse_timestamp_map)
        })?;
    let mpegts = mpegts?;
    let local_secs = crate::playback::hls_master::parse_vtt_time(local.as_deref()?)?;
    Some((mpegts as i64).saturating_add(
        ((window_start_ms as f64 / 1000.0 - local_secs) * 90_000.0).round() as i64,
    ))
}

/// [`offset_from_body_map`] for a rendition: re-reads the same body the cues
/// were parsed from (a small VTT file, not the video) and derives its map.
/// `None` leaves the caller on the nominal fallback.
async fn upstream_segment_map_offset(
    state: &AppState,
    rendition: &crate::playback::session::SubtitleRendition,
    window_start_ms: i64,
) -> Option<i64> {
    let crate::playback::session::SubtitleRenditionSource::External(descriptor) =
        &rendition.source
    else {
        return None;
    };
    let bytes = crate::api::subtitles::fetch_external_subtitle_bytes_limited(
        state,
        descriptor,
        16 * 1024 * 1024,
    )
    .await
    .ok()?;
    offset_from_body_map(&String::from_utf8_lossy(&bytes), window_start_ms)
}

/// MPEGTS anchor for an upstream rendition window, in 90 kHz ticks: the
/// nominal window start plus the MPEG-TS mux delay ffmpeg-written sources
/// carry (zero for fMP4, whose timestamps start at zero). This is the
/// fallback for when the upstream segment's own `X-TIMESTAMP-MAP` cannot be
/// read (see [`offset_from_body_map`]): without a local ffmpeg run there is
/// no segment to probe, so it stays approximate for TS upstreams - the window
/// start comes from the playlist's media sequence and target duration, and
/// the cues can be off by an unknown mux delay. The client still gets a
/// monotonic timeline, which keeps consecutive subtitle fragments in order.
fn upstream_timestamp_map_offset(window_start_ticks: i64, fmp4: bool) -> i64 {
    window_start_ticks * 9 / 1000
        + if fmp4 {
            0
        } else {
            crate::playback::hls_master::MPEGTS_MUX_DELAY_TICKS
        }
}

/// Fetch and parse the first variant playlist of an upstream live master.
///
/// A burst of segment requests for one rendition shares the read: the parsed
/// playlist is reused for [`LIVE_PLAYLIST_REUSE`]. Any variant shares the
/// segment timeline (only the bitrate differs), so the first one is as good
/// as the one the client actually plays - which remux never sees, since the
/// rewritten master points the client straight at the upstream variants.
async fn fetch_live_playlist(
    upstream: &crate::playback::session::UpstreamRenditionSession,
) -> Option<crate::playback::hls_playlist::MediaPlaylist> {
    const LIVE_PLAYLIST_REUSE: std::time::Duration = std::time::Duration::from_secs(2);
    {
        let cached = upstream
            .last_playlist
            .lock()
            .await;
        if let Some((fetched_at, playlist)) = cached.as_ref()
            && fetched_at.elapsed() < LIVE_PLAYLIST_REUSE
        {
            return Some(playlist.clone());
        }
    }
    let url = upstream
        .variant_url
        .lock()
        .await
        .clone()?;
    let descriptor = crate::stream::StreamDescriptor::Http {
        url: url.to_string(),
        request_headers: upstream
            .request_headers
            .clone(),
        response_headers: Default::default(),
    };
    let (body, _) = descriptor
        .fetch_playlist_text()
        .await
        .ok()?;
    let playlist = crate::playback::hls_playlist::parse_media_playlist(&body)?;
    *upstream
        .last_playlist
        .lock()
        .await = Some((std::time::Instant::now(), playlist.clone()));
    Some(playlist)
}

/// The window of a live upstream segment: from the timeline when the playlist
/// request already recorded it, else after fetching the variant playlist.
async fn live_segment_window(
    upstream: &crate::playback::session::UpstreamRenditionSession,
    segment: u64,
) -> Option<(f64, f64)> {
    if let Some(window) = upstream
        .live_timeline
        .lock()
        .await
        .window(segment)
    {
        return Some(window);
    }
    let playlist = fetch_live_playlist(upstream).await?;
    let mut timeline = upstream
        .live_timeline
        .lock()
        .await;
    timeline.update(&playlist);
    timeline.window(segment)
}

/// `seg_{:08}.vtt` for a live rendition, indexed by the upstream media
/// sequence (no zero-padding strictness: the index is a running counter).
fn parse_live_subtitle_segment_file(segment_file: &str) -> Option<u64> {
    segment_file
        .strip_prefix("seg_")?
        .strip_suffix(".vtt")?
        .parse()
        .ok()
}

/// `seg_{:05}.vtt` as generated by `engine::generate_subtitle_playlist`,
/// parsed strictly: the rendition routes take a client-supplied
/// filename, unlike the A/V segment routes' lax handling.
fn parse_subtitle_segment_file(segment_file: &str) -> Option<i64> {
    let digits = segment_file
        .strip_prefix("seg_")?
        .strip_suffix(".vtt")?;
    let index: i64 = digits
        .parse()
        .ok()?;
    (index >= 0 && segment_file == format!("seg_{index:05}.vtt")).then_some(index)
}

fn external_cue_cache_key(descriptor: &crate::stream::StreamDescriptor) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!("{descriptor:?}").hash(&mut hasher);
    format!("hls-subtitle-cues-ext:{:016x}", hasher.finish())
}

/// Load (once per session and track) and cache a rendition's cues:
/// embedded tracks from the SRT extraction cache the subtitle
/// endpoint already maintains, external tracks through the stream
/// layer. Every attempt is time-bounded (extraction itself is
/// single-flight and detached, so a timed-out wait here does not
/// cancel it for other callers), size-capped before the bytes are
/// read, and negatively cached for 30s so a dead upstream is not
/// re-fetched once per segment request.
async fn load_rendition_cues(
    state: &AppState,
    rendition: &SubtitleRendition,
    probe: Option<&api::MediaSourceInfo>,
    input_url: &str,
    item_id: Uuid,
    media_source_id: Uuid,
) -> anyhow::Result<Arc<Vec<crate::conversions::SubtitleCue>>> {
    const MAX_CUE_BYTES: u64 = 16 * 1024 * 1024;
    if let Some(cues) = rendition
        .cues
        .get()
    {
        return Ok(cues.clone());
    }
    // One load attempt at a time per rendition: concurrent segment
    // requests for the same track wait for the first attempt's
    // outcome instead of stampeding the upstream (embedded
    // extraction is single-flight downstream already; external
    // fetches are not).
    let _load_guard = rendition
        .cues_load_lock
        .lock()
        .await;
    if let Some(cues) = rendition
        .cues
        .get()
    {
        return Ok(cues.clone());
    }
    {
        let failed_at = rendition
            .cues_failed_at
            .lock()
            .await;
        if let Some(at) = *failed_at
            && at.elapsed() < std::time::Duration::from_secs(30)
        {
            anyhow::bail!("subtitle rendition load failed recently");
        }
    }
    let attempt = async {
        // Parsed cues are shared across sessions through the app
        // store (the same weighted cache the sidecar routes use):
        // embedded keyed by cache-file identity (path, len, mtime —
        // a re-extraction changes the stamp), externals by a hash
        // of their descriptor with a shorter TTL (upstream bytes
        // can change or expire). The per-session OnceCell above
        // still wins within this session.
        match &rendition.source {
            SubtitleRenditionSource::Embedded { stream_index } => {
                let probe = probe.ok_or_else(|| {
                    anyhow::anyhow!("rendition without a probe snapshot")
                })?;
                let path = tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    crate::api::subtitles::ensure_subtitle_cached(
                        &state
                            .ctx
                            .config
                            .data_dir,
                        input_url,
                        probe,
                        item_id,
                        media_source_id,
                        *stream_index,
                        api::SubtitleCodec::Srt,
                    ),
                )
                .await
                .map_err(|_| anyhow::anyhow!("subtitle extraction timed out"))??;
                let meta = tokio::fs::metadata(&path)
                    .await
                    .map_err(|e| anyhow::anyhow!("stat subtitle cache: {e}"))?;
                if meta.len() > MAX_CUE_BYTES {
                    anyhow::bail!("cached subtitle exceeds 16 MiB");
                }
                let mtime_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| {
                        t.duration_since(std::time::UNIX_EPOCH)
                            .ok()
                    })
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let key = format!(
                    "hls-subtitle-cues:{}:{}:{mtime_nanos}",
                    path.display(),
                    meta.len()
                );
                if let Some(cached) = state
                    .ctx
                    .store
                    .get::<Vec<crate::conversions::SubtitleCue>>(&key)
                {
                    return Ok(cached);
                }
                let bytes = tokio::fs::read(&path)
                    .await
                    .map_err(|e| anyhow::anyhow!("read subtitle cache: {e}"))?;
                let cues = Arc::new(crate::api::subtitles::parse_subtitle_cues(&bytes));
                state
                    .ctx
                    .store
                    .save_arc_with_weight(
                        key,
                        cues.clone(),
                        (meta.len() as u32).max(1024),
                        std::time::Duration::from_secs(6 * 60 * 60),
                    );
                Ok(cues)
            }
            SubtitleRenditionSource::External(descriptor) => {
                let key = external_cue_cache_key(descriptor);
                if let Some(cached) = state
                    .ctx
                    .store
                    .get::<Vec<crate::conversions::SubtitleCue>>(&key)
                {
                    return Ok(cached);
                }
                let bytes = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    crate::api::subtitles::fetch_external_subtitle_bytes_limited(
                        state,
                        descriptor,
                        MAX_CUE_BYTES as usize,
                    ),
                )
                .await
                .map_err(|_| anyhow::anyhow!("external subtitle fetch timed out"))??;
                let cues = Arc::new(crate::api::subtitles::parse_subtitle_cues(&bytes));
                state
                    .ctx
                    .store
                    .save_arc_with_weight(
                        key,
                        cues.clone(),
                        (bytes.len() as u32).max(1024),
                        std::time::Duration::from_secs(3600),
                    );
                Ok(cues)
            }
        }
    };
    match attempt.await {
        Ok(cues) => {
            // A concurrent caller may have populated the cell first;
            // either Arc is the same parse of the same bytes.
            let _ = rendition
                .cues
                .set(cues.clone());
            Ok(rendition
                .cues
                .get()
                .cloned()
                .unwrap_or(cues))
        }
        Err(error) => {
            let mut failed_at = rendition
                .cues_failed_at
                .lock()
                .await;
            *failed_at = Some(std::time::Instant::now());
            Err(error)
        }
    }
}

/// The `MPEGTS` timestamp-map value for a rendition segment
/// covering `window_start_ticks`: the video PTS at the window
/// start, so window-local cue times (see `render_vtt_segment`)
/// land on the frames they belong to. Anchored on ffmpeg's own
/// playlist in the output dir, whose EXTINF durations are the
/// *actual* segment durations — the nominal segment grid is only
/// exact for re-encoded video (forced keyframes), while copied
/// video cuts on source keyframes and drifts from the grid
/// without bound. The entry at or before the window gives its
/// actual start on the source timeline (nominal run start plus
/// cumulative actual durations); the landing-keyframe delta at
/// a seek remains as error, bounded by one GOP. Probes are
/// single-flight per session and cached per (run start, window);
/// the parsed ffmpeg playlist is cached by file stamp. Failures
/// fall back (uncached) to the nominal grid plus the container
/// mux delay (fMP4 rebases to 0 via `-start_at_zero`; TS uses the
/// measured ~1.48s delay, 133200 ticks at 90kHz, for zero-start
/// sources — Jellyfin's fixed 900000 would land cues ~8.5s late).
async fn rendition_timestamp_map_offset(
    cache: &Arc<std::sync::Mutex<std::collections::HashMap<(i64, i64), i64>>>,
    probe_lock: &Arc<tokio::sync::Mutex<()>>,
    playlist_cache: &Arc<std::sync::Mutex<Option<(u64, u64, Vec<(i64, i64)>)>>>,
    output_dir: &std::path::Path,
    use_fmp4: bool,
    segment_length: u32,
    start_time_secs: u32,
    window_start_ticks: i64,
) -> i64 {
    let seglen_ms = i64::from(segment_length) * 1_000;
    let window_start_ms = window_start_ticks / 10_000;
    let fallback = window_start_ticks * 9 / 1000
        + if use_fmp4 {
            0
        } else {
            crate::playback::hls_master::MPEGTS_MUX_DELAY_TICKS
        };
    if segment_length == 0 {
        return fallback;
    }
    let seglen_ticks = i64::from(segment_length) * 10_000_000;
    let video_index = window_start_ticks / seglen_ticks;
    let key = (i64::from(start_time_secs), window_start_ticks);
    if let Ok(map) = cache.lock() {
        if let Some(offset) = map.get(&key) {
            return *offset;
        }
    }
    // One probe at a time per session: a player touching several
    // rendition tracks for the same window would otherwise spawn a
    // ffprobe per track. Uncontended in steady state (one probe
    // per 30s window, cached thereafter).
    let _probe_guard = probe_lock
        .lock()
        .await;
    if let Ok(map) = cache.lock() {
        if let Some(offset) = map.get(&key) {
            return *offset;
        }
    }
    // The entry at or before the window's video segment gives its
    // actual start; before the run's first segment, extrapolate
    // nominally backwards from the first entry. The parsed entries
    // are cached by the playlist file's (len, mtime) stamp — the
    // file only grows within a run, so a changed stamp is the
    // invalidation signal.
    let playlist_path = output_dir.join("main.m3u8");
    let stamp = tokio::fs::metadata(&playlist_path)
        .await
        .ok()
        .and_then(|meta| {
            meta.modified()
                .ok()
                .and_then(|modified| {
                    modified
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                })
                .map(|d| (meta.len(), d.as_nanos() as u64))
        });
    let entries = {
        let cached = stamp.and_then(|(len, mtime)| {
            playlist_cache
                .lock()
                .ok()
                .and_then(|guard| {
                    guard
                        .as_ref()
                        .filter(|(l, t, _)| *l == len && *t == mtime)
                        .map(|(_, _, entries)| entries.clone())
                })
        });
        match cached {
            Some(entries) => entries,
            None => {
                let text = tokio::fs::read_to_string(&playlist_path)
                    .await
                    .unwrap_or_default();
                let parsed = parse_ffmpeg_segment_durations(&text);
                if let (Ok(mut guard), Some((len, mtime))) =
                    (playlist_cache.lock(), stamp)
                {
                    *guard = Some((len, mtime, parsed.clone()));
                }
                parsed
            }
        }
    };
    let Some(&first_index) = entries
        .first()
        .map(|(index, _)| index)
    else {
        return fallback;
    };
    let nominal_first_ms = first_index * seglen_ms;
    let (entry_index, entry_cum_ms) = entries
        .iter()
        .rev()
        .find(|(index, _)| *index <= video_index)
        .or_else(|| entries.first())
        .copied()
        .unwrap_or((video_index, 0));
    let entry_actual_start_ms = nominal_first_ms + entry_cum_ms;
    let ext = if use_fmp4 { "m4s" } else { "ts" };
    let segment_path = output_dir.join(format!("segment_{entry_index:05}.{ext}"));
    // Fast path: a segment that already exists with content can be
    // probed immediately (its first packet is at the file start);
    // only pay the stability wait when it hasn't appeared yet.
    let ready =
        matches!(
            tokio::fs::metadata(&segment_path).await,
            Ok(meta) if meta.len() > 0
        ) || wait_for_file_ready(&segment_path, std::time::Duration::from_secs(3))
            .await;
    if !ready {
        return fallback;
    }
    let input = if use_fmp4 {
        let init_path = output_dir.join("init.mp4");
        if tokio::fs::metadata(&init_path)
            .await
            .is_err()
        {
            return fallback;
        }
        // The concat protocol breaks on a `|` or `:` in the data
        // dir; output dirs are server-generated under it, and a
        // probe failure just falls back to the constant above.
        format!("concat:{}|{}", init_path.display(), segment_path.display())
    } else {
        segment_path
            .to_string_lossy()
            .into_owned()
    };
    let probed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new(crate::tools::ffprobe())
            .hide_console()
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
                "-read_intervals",
                "%+#1",
            ])
            .arg(&input)
            .output(),
    )
    .await;
    let Ok(Ok(output)) = probed else {
        return fallback;
    };
    if !output
        .status
        .success()
    {
        return fallback;
    }
    let Some(first_pts_secs) = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .and_then(|line| {
            line.trim()
                .parse::<f64>()
                .ok()
        })
    else {
        return fallback;
    };
    let first_pts_ticks = (first_pts_secs * 90_000.0).round() as i64;
    // PTS at the window start = the entry segment's first PTS
    // shifted by the distance from its actual start to the window
    // start along the source timeline (ms → 90kHz ticks). A seek
    // landing before the nominal start cannot be expressed as a
    // negative MPEGTS offset; clamp and let the player's
    // segment-discontinuity handling absorb the rest.
    let offset =
        (first_pts_ticks + (window_start_ms - entry_actual_start_ms) * 90).max(0);
    if let Ok(mut map) = cache.lock() {
        map.insert(key, offset);
    }
    offset
}

/// Cumulative actual starts (ms, relative to the first segment's
/// actual start) per segment index, from ffmpeg's own playlist in
/// the session output dir. Durations are the EXTINF values ffmpeg
/// actually wrote — keyframe-snapped for copied video — so these
/// are the starts the video frames really have, unlike the nominal
/// segment grid the generated variant playlist advertises.
fn parse_ffmpeg_segment_durations(playlist: &str) -> Vec<(i64, i64)> {
    let mut entries = Vec::new();
    let mut cumulative_ms: i64 = 0;
    let mut pending_dur_ms: Option<i64> = None;
    for line in playlist.lines() {
        let line = line.trim();
        if let Some(extinf) = line.strip_prefix("#EXTINF:") {
            pending_dur_ms = extinf
                .split(',')
                .next()
                .and_then(|value| {
                    value
                        .trim()
                        .parse::<f64>()
                        .ok()
                })
                .map(|secs| (secs * 1000.0).round() as i64);
        } else if !line.is_empty() && !line.starts_with('#') {
            let name = line
                .rsplit('/')
                .next()
                .unwrap_or(line)
                .split('?')
                .next()
                .unwrap_or(line);
            let index = name
                .strip_prefix("segment_")
                .and_then(|rest| {
                    rest.split('.')
                        .next()
                })
                .and_then(|digits| {
                    digits
                        .parse::<i64>()
                        .ok()
                });
            if let (Some(dur), Some(index)) = (pending_dur_ms.take(), index) {
                entries.push((index, cumulative_ms));
                cumulative_ms += dur;
            }
        }
    }
    entries
}

fn strip_segment_extension(filename: &str) -> String {
    filename
        .rsplit_once('.')
        .map(|(name, _ext)| name.to_string())
        .unwrap_or_else(|| filename.to_string())
}

/// Find the highest segment index currently on disk in `dir`.
async fn get_current_transcoding_index(dir: &std::path::Path) -> Option<u32> {
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .ok()?;
    let mut max_idx: Option<u32> = None;
    while let Ok(Some(entry)) = entries
        .next_entry()
        .await
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Accept both MPEG-TS (.ts) and fMP4 (.m4s) segment files.
        if let Some(idx_str) = name
            .strip_suffix(".ts")
            .or_else(|| name.strip_suffix(".m4s"))
            .and_then(|s| {
                s.rsplit('_')
                    .next()
            })
        {
            if let Ok(idx) = idx_str.parse::<u32>() {
                max_idx = Some(max_idx.map_or(idx, |m: u32| m.max(idx)));
            }
        }
    }
    max_idx
}

/// Serve a complete on-disk file with a `Content-Length` header.
///
/// HLS init/fragments are always fetched whole by players, so byte-range
/// handling isn't needed — but the length header lets the browser size the
/// response up front instead of reading a chunked stream.
///
/// A restarted transcode (seek, audio-track switch) rewrites files under the
/// same URLs, so the response must not be cached blindly: it carries an `ETag`
/// derived from the file and the client revalidates (`no-cache`) instead of
/// reusing a fragment or init segment of the previous run.
async fn serve_file_with_length(
    path: &std::path::Path,
    content_type: &str,
    if_none_match: Option<&str>,
) -> Result<Response<Body>> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        // A segment that is gone — not written yet, or cleaned up after a
        // restart — is missing, not a server fault. A 500 tells the player the
        // request is permanently broken, so it aborts the stream instead of
        // retrying it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(
                anyhow::anyhow!("not found").context_not_found("segment not found")
            );
        }
        Err(e) => {
            return Err(anyhow::Error::from(e).context_internal("segment read failed"));
        }
    };
    let meta = file
        .metadata()
        .await?;
    let file_size = meta.len();
    let etag = file_etag(&meta);
    if etag_matches(if_none_match, &etag) {
        return Ok(Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header("ETag", etag)
            .header("Cache-Control", "no-cache")
            .body(Body::empty())
            .unwrap());
    }
    let body = Body::from_stream(ReaderStream::new(file));
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Content-Length", file_size)
        .header("ETag", etag)
        .header("Cache-Control", "no-cache")
        .body(body)
        .unwrap())
}

/// Validator that changes whenever ffmpeg rewrites the file.
fn file_etag(meta: &std::fs::Metadata) -> String {
    let modified = meta
        .modified()
        .ok()
        .and_then(|m| {
            m.duration_since(std::time::UNIX_EPOCH)
                .ok()
        })
        .map_or(0, |d| d.as_nanos());
    format!("\"{:x}-{:x}\"", modified, meta.len())
}

/// Whether an `If-None-Match` header names this ETag (or `*`).
fn etag_matches(if_none_match: Option<&str>, etag: &str) -> bool {
    if_none_match.is_some_and(|v| {
        v.split(',')
            .map(str::trim)
            .any(|c| c == "*" || c.trim_start_matches("W/") == etag)
    })
}

fn if_none_match(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| {
            v.to_str()
                .ok()
        })
        .map(str::to_owned)
}

/// Poll until `path` exists with a non-zero size and stays unchanged across
/// consecutive polls.
///
/// ffmpeg creates HLS init/segment files *before* flushing their content, so
/// checking existence alone can serve a 0-byte init segment to the player —
/// the browser's MSE/AVFoundation decoder can't initialize from an empty init
/// and playback fails hard until the user re-enters (by which time the file is
/// complete). Returns true once the file is ready (or already was).
async fn wait_for_file_ready(
    path: &std::path::Path,
    timeout: std::time::Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_size: Option<u64> = None;
    let mut stable = 0u32;
    while tokio::time::Instant::now() < deadline {
        match tokio::fs::metadata(path).await {
            Ok(meta) if meta.len() > 0 => {
                if Some(meta.len()) == last_size {
                    stable += 1;
                    if stable >= 2 {
                        return true;
                    }
                } else {
                    stable = 0;
                }
                last_size = Some(meta.len());
            }
            _ => {
                last_size = None;
                stable = 0;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    // Last chance: file exists and is non-empty right now.
    matches!(tokio::fs::metadata(path).await, Ok(m) if m.len() > 0)
}

/// How long to hold a segment request while ffmpeg finishes writing it.
///
/// ffmpeg writes a segment in well under a second, so a few seconds covers
/// the create-before-write race. A live source has no past: once that window
/// has passed the segment will not appear, and holding the request longer only
/// makes the player's own request time out and give up for good on a stream it
/// would otherwise have reloaded and resumed. VOD keeps the long wait, where a
/// stalled encoder is worth waiting out.
fn segment_wait(is_live: bool) -> std::time::Duration {
    const LIVE_SECS: u64 = 3;
    const VOD_SECS: u64 = 60;
    std::time::Duration::from_secs(if is_live { LIVE_SECS } else { VOD_SECS })
}

/// How long a request for `init.mp4` waits for ffmpeg to write it: as long as
/// a media segment, but never less than the 10 s it always had, which a live
/// re-request after an ffmpeg restart still needs.
fn init_wait(is_live: bool) -> std::time::Duration {
    segment_wait(is_live).max(std::time::Duration::from_secs(10))
}

async fn hls_segment_inner(
    state: AppState,
    segment_id: String,
    path_session_id: Option<String>,
    q: api::HlsVideoQuery,
    if_none_match: Option<String>,
) -> Result<impl IntoResponse> {
    let play_session_id = path_session_id
        .or_else(|| {
            q.play_session_id
                .clone()
        })
        .context_not_found("PlaySessionId is required")?;
    trace!(
        segment_id = %segment_id,
        play_session_id = %play_session_id,
        runtime_ticks = ?q.runtime_ticks,
        "HLS segment request"
    );

    let session = state
        .ctx
        .sessions
        .get_transcode(&play_session_id);

    // The fMP4 init segment is served at "init.mp4" — strip_segment_extension
    // reduces that to "init", so we detect it here and serve it directly.
    if segment_id == "init" {
        let init_path = match &session {
            Some(s) => s
                .read()
                .await
                .init_segment_path(),
            None => state
                .ctx
                .sessions
                .segment_path(&play_session_id, "init.mp4")
                .await
                .with_extension("mp4"),
        };
        // Wait for ffmpeg to write the init segment. Merely checking existence
        // is not enough: ffmpeg creates init.mp4 before buffering its content
        // out, so serving it in that window yields an empty init segment that
        // breaks the browser's decoder. Wait until the file is non-empty and
        // stable, as long as for a media segment: a torrent can take longer
        // than 10 s to deliver its first bytes, and a 404 here makes the web
        // client give up and start the whole playback over.
        if let Some(s) = &session {
            let is_live = s
                .read()
                .await
                .is_live;
            if !wait_for_file_ready(&init_path, init_wait(is_live)).await {
                None::<()>.context_not_found("fMP4 init segment not ready")?;
            }
        } else if !init_path.exists() {
            None::<()>.context_not_found("fMP4 init segment not ready")?;
        }
        state
            .ctx
            .sessions
            .ping(&play_session_id);
        return serve_file_with_length(
            &init_path,
            "video/mp4",
            if_none_match.as_deref(),
        )
        .await;
    }

    // Derive the segment path — either from the live session or from the base
    // dir directly (handles server restart where session is gone but files remain).
    let segment_path = match &session {
        Some(s) => s
            .read()
            .await
            .segment_path(&segment_id),
        None => {
            state
                .ctx
                .sessions
                .segment_path(&play_session_id, &segment_id)
                .await
        }
    };

    // Parse the requested segment index from the filename.
    let requested_idx: Option<u32> = segment_id
        .rsplit('_')
        .next()
        .and_then(|n| {
            n.parse::<u32>()
                .ok()
        });

    if let Some(ref session) = session {
        // Update playback position for the buffer monitor.
        if let Some(idx) = requested_idx {
            use std::sync::atomic::Ordering;
            let s = session
                .read()
                .await;
            let prev = s
                .last_segment_index
                .load(Ordering::Relaxed);
            if idx > prev {
                s.last_segment_index
                    .store(idx, Ordering::Relaxed);
            }
        }
    }

    // If the segment doesn't exist and we have a live session, check whether
    // FFmpeg needs to be restarted at a different position (like Jellyfin does).
    if !segment_path.exists() {
        if let (Some(session), Some(requested_idx)) = (&session, requested_idx) {
            // Serialise the start/restart decision with session creation and
            // with other segment requests: a session that has not started yet
            // would otherwise get one ffmpeg per concurrent request.
            let _start_guard = TRANSCODE_CREATE_LOCKS
                .lock(play_session_id.clone())
                .await;
            let s = session
                .read()
                .await;
            let output_dir = s
                .output_dir
                .clone();
            let segment_length = s.segment_length;
            let current_idx = get_current_transcoding_index(&output_dir).await;
            let segment_gap_threshold = 24 / segment_length;

            // A live segment older than the newest has left the sliding
            // window: restarting ffmpeg cannot bring it back (a live source
            // has no past) and would wipe what is still kept.
            if s.is_live && current_idx.is_some_and(|cur| requested_idx < cur) {
                drop(s);
                return Err(anyhow::anyhow!("segment expired")
                    .context_not_found("segment is no longer available"));
            }

            let run_start_idx = s.start_time_secs / segment_length.max(1);
            let needs_restart = transcode_needs_restart(
                s.is_live,
                &s.state,
                current_idx,
                run_start_idx,
                requested_idx,
                segment_length,
            );

            if needs_restart {
                debug!(
                    requested_idx,
                    ?current_idx,
                    segment_gap_threshold,
                    "Segment-driven transcode restart"
                );

                // Gather params we need before dropping the read lock.
                let input_url = s
                    .input_url
                    .clone();
                let input_is_hls = s.input_is_hls;
                let video_codec = s
                    .video_codec
                    .clone();
                let audio_codec = s
                    .audio_codec
                    .clone();
                let audio_track = s.audio_track;
                let audio_stream_index = s.audio_stream_index;
                let audio_stream_ordinal = s.source_audio_ordinal;
                let audio_channels = s.audio_channels;
                let subtitle_track = s.subtitle_track;
                let subtitle_stream_index = s.subtitle_stream_index;
                let burn_subtitle = s.burn_subtitle;
                let video_bitrate = s.video_bitrate;
                // The VOD playlist's segment URLs carry no size: keep the
                // session's, unless this request names one itself.
                let (max_width, max_height) = (s.max_width, s.max_height);
                drop(s);

                // Kill running FFmpeg and clean up stale segments (params
                // like bitrate/codec may change, so old segments are invalid).
                {
                    let (kill_tx, wait_done) = {
                        let mut s = session
                            .write()
                            .await;
                        (
                            s.kill_tx
                                .take(),
                            s.wait_done
                                .clone(),
                        )
                    };
                    if let Some(kill_tx) = kill_tx {
                        let notification = wait_done.notified();
                        let _ = kill_tx.send(());
                        notification.await;
                    }
                }
                let _ = tokio::fs::remove_dir_all(&output_dir).await;
                let _ = tokio::fs::create_dir_all(&output_dir).await;

                // Calculate the seek position from the runtimeTicks query param
                // (cumulative ticks to start of this segment) provided by our
                // server-generated VOD playlist. Fall back to segment_index * segment_length.
                let start_time_ticks = q
                    .runtime_ticks
                    .unwrap_or_else(|| {
                        (requested_idx as i64 * segment_length as i64)
                            .to_ticks(TickUnit::Seconds)
                            .unwrap_or(0)
                    });

                let encoding_opts = crate::db::Settings::get_encoding_config(
                    &state
                        .ctx
                        .db,
                )
                .await
                .unwrap_or_default();
                let params = crate::playback::engine::TranscodeParams {
                    input_url,
                    input_is_hls,
                    output_dir: output_dir.clone(),
                    video_codec,
                    audio_codec,
                    segment_length,
                    start_time_ticks: Some(start_time_ticks),
                    max_width: q
                        .max_width
                        .map(|v| v as u32)
                        .or(max_width),
                    max_height: q
                        .max_height
                        .map(|v| v as u32)
                        .or(max_height),
                    video_bitrate,
                    audio_bitrate: q
                        .audio_bit_rate
                        .map(|v| v as u32),
                    audio_channels,
                    audio_track,
                    subtitle_track,
                    audio_stream_index,
                    audio_stream_ordinal,
                    subtitle_stream_index,
                    burn_subtitle,
                    subtitle_width: None,
                    subtitle_height: None,
                    encoding_preset: encoding_opts.encoding_preset,
                    source_video_codec: session
                        .read()
                        .await
                        .source_video_codec
                        .clone(),
                    source_audio_codec: session
                        .read()
                        .await
                        .source_audio_codec
                        .clone(),
                    hevc_copy_tag: session
                        .read()
                        .await
                        .hevc_copy_tag
                        .clone(),
                    segment_container: session
                        .read()
                        .await
                        .segment_container,
                    source_frame_rate: session
                        .read()
                        .await
                        .source_frame_rate,
                    accelerator: {
                        let s = session
                            .read()
                            .await;
                        hw_accel::for_source(
                            &encoding_opts,
                            s.source_video_codec
                                .as_deref(),
                            s.source_video_bit_depth,
                        )
                    },
                    source_video_range_type: session
                        .read()
                        .await
                        .source_video_range_type,
                    enable_tonemapping: encoding_opts
                        .enable_tonemapping
                        .unwrap_or(false),
                    enable_vpp_tonemapping: encoding_opts
                        .enable_vpp_tonemapping
                        .unwrap_or(false),
                    tonemapping_algorithm: encoding_opts
                        .tonemapping_algorithm
                        .unwrap_or_else(|| "hable".to_string()),
                    tonemapping_desat: encoding_opts
                        .tonemapping_desat
                        .unwrap_or(0.0),
                    tonemapping_peak: encoding_opts
                        .tonemapping_peak
                        .unwrap_or(0.0),
                    allow_hevc_encoding: encoding_opts
                        .allow_hevc_encoding
                        .unwrap_or(false),
                    allow_av1_encoding: encoding_opts
                        .allow_av1_encoding
                        .unwrap_or(false),
                    h264_crf: encoding_opts
                        .h264_crf
                        .unwrap_or(23),
                    is_live: false,
                    normalize_audio_loudness: encoding_opts
                        .normalize_audio_loudness
                        .unwrap_or(false),
                };

                // Reinitialise the session's state for the new transcode run.
                {
                    let mut s = session
                        .write()
                        .await;
                    s.state = TranscodeState::Starting;
                    let _ = s
                        .state_tx
                        .send(TranscodeState::Starting);
                    s.start_time_secs = (start_time_ticks / 10_000_000) as u32;
                    s.playback_offset_secs
                        .store(s.start_time_secs, std::sync::atomic::Ordering::Relaxed);
                }

                let start_secs = (start_time_ticks / 10_000_000) as u32;
                let resolution = match (params.max_width, params.max_height) {
                    (Some(w), Some(h)) => format!("{w}x{h}"),
                    (Some(w), None) => format!("{w}w"),
                    (None, Some(h)) => format!("{h}h"),
                    _ => "native".to_string(),
                };
                info!(
                    play_session_id = %play_session_id,
                    requested_idx,
                    start_secs,
                    resolution,
                    video_bitrate = ?params.video_bitrate,
                    "▶ Playback started (transcode)"
                );
                // Start it here rather than in a detached task: the state
                // it sets (Running) is what tells a concurrent segment
                // request that ffmpeg is already on its way.
                if let Err(e) =
                    crate::playback::engine::start_transcode(session.clone(), params)
                        .await
                {
                    error!("Transcode restart failed: {:#}", e);
                }
            } // needs_restart
        }
    }

    // Wait for ffmpeg to produce the segment (also waiting until it is
    // non-empty — same create-before-write race as the init segment).
    // If there's no live session (e.g. after server restart), only serve from disk.
    //
    // A live segment that is not on disk yet gets a short wait only: holding it
    // for a minute makes the player's own request time out and it never asks
    // again, so the stream stops for good.
    let is_live = match &session {
        Some(s) => {
            s.read()
                .await
                .is_live
        }
        None => false,
    };
    if session.is_some()
        && !wait_for_file_ready(&segment_path, segment_wait(is_live)).await
    {
        // fall through to the not-found error below
    }

    if !segment_path.exists() {
        if session.is_none() {
            None::<()>.context_not_found(&format!(
                "transcode session {} gone and segment {} not on disk",
                play_session_id, segment_id
            ))?;
        }
        None::<()>.context_not_found(&format!(
            "segment {} not ready after timeout",
            segment_id
        ))?;
    }

    // Keep the session alive — the segment request counts as activity.
    state
        .ctx
        .sessions
        .ping(&play_session_id);

    // fMP4 segments (.m4s) use video/mp4; MPEG-TS segments use video/mp2t.
    let content_type = if segment_path
        .extension()
        .and_then(|e| e.to_str())
        == Some("m4s")
    {
        "video/mp4"
    } else {
        "video/mp2t"
    };

    serve_file_with_length(&segment_path, content_type, if_none_match.as_deref()).await
}

#[cfg(test)]
mod tests {
    use super::SegmentContainer::{Fmp4, Ts};
    use crate::playback::codec::CodecTarget;
    use remux_sdks::remux::VideoContainer;

    /// ffprobe's `csv=p=0` output ends the single field with a comma
    /// (`"13486.739000,"`); parsing it verbatim always fails, which
    /// silently disabled live subtitle alignment (`video_timeline`
    /// returning `None` for every segment).
    #[test]
    fn first_packet_pts_parses_ffprobe_csv_output() {
        assert_eq!(super::first_packet_pts("13486.739000,\n"), Some(13486.739));
        assert_eq!(super::first_packet_pts("13486.739000\n"), Some(13486.739));
        assert_eq!(super::first_packet_pts("  12.5, \n"), Some(12.5));
        assert_eq!(super::first_packet_pts(""), None);
        assert_eq!(super::first_packet_pts("N/A,\n"), None);
    }

    /// The upstream rendition anchor is the window start on the video
    /// timeline: TS output adds the mux delay, fMP4 is rebased to zero.
    #[test]
    fn upstream_timestamp_map_offset_follows_the_container() {
        use crate::playback::hls_master::MPEGTS_MUX_DELAY_TICKS;
        // 10 s, in the 100 ns ticks the window bounds use.
        let window_start = 10 * 10_000_000i64;
        let window_ticks = window_start * 9 / 1000;
        assert_eq!(
            super::upstream_timestamp_map_offset(window_start, false),
            window_ticks + MPEGTS_MUX_DELAY_TICKS
        );
        assert_eq!(
            super::upstream_timestamp_map_offset(window_start, true),
            window_ticks
        );
    }

    /// The upstream segment's own map wins over the nominal window: the
    /// rendered cues keep their real relation to the video PTS.
    #[test]
    fn the_body_timestamp_map_anchors_the_window() {
        // A cue at body-local 10 s is at video 900000 ticks; the window
        // starts at 12 s on the source timeline.
        let body = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:10.000\n\n00:00:10.000 --> 00:00:11.000\nhi\n";
        assert_eq!(super::offset_from_body_map(body, 12_000), Some(1_080_000));
        // No map (or a map without LOCAL) leaves the caller on the fallback.
        assert_eq!(
            super::offset_from_body_map(
                "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nx\n",
                0
            ),
            None
        );
    }

    /// A cached timeline must grow with the playlist: returning the
    /// snapshot taken at first probe froze the aligned subtitle
    /// playlist at the first video fragments, starved it, then
    /// disengaged alignment mid-session (sequence renumbering).
    #[test]
    fn cached_timeline_extends_as_the_playlist_grows() {
        use crate::playback::hls_master::VideoTimelineEntry;
        let entry = |sequence: u64, duration: f64, pts: i64| VideoTimelineEntry {
            sequence,
            duration,
            pts,
        };
        let cached = vec![entry(0, 6.0, 900_000), entry(1, 6.0, 1_440_000)];
        let grown: Vec<(u64, f64, String)> = [(0, 6.0), (1, 6.0), (2, 5.0), (3, 7.0)]
            .iter()
            .map(|(seq, dur)| (*seq, *dur, format!("segment_{seq:05}.ts")))
            .collect();
        let extended = super::extend_video_timeline(&cached, &grown).unwrap();
        assert_eq!(
            extended
                .iter()
                .map(|e| (e.sequence, e.pts))
                .collect::<Vec<_>>(),
            vec![
                (0, 900_000),
                (1, 1_440_000),
                (2, 1_980_000),
                (3, 1_980_000 + 450_000)
            ]
        );
        // A sliding window trims entries it has dropped, keeping PTS.
        let windowed: Vec<(u64, f64, String)> = [(2, 5.0), (3, 7.0), (4, 6.0)]
            .iter()
            .map(|(seq, dur)| (*seq, *dur, format!("segment_{seq:05}.ts")))
            .collect();
        let extended = super::extend_video_timeline(&cached, &windowed).unwrap();
        assert_eq!(
            extended
                .iter()
                .map(|e| e.sequence)
                .collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(extended[0].pts, 1_980_000);
        // A jump past the cache cannot be bridged by extension.
        let jumped: Vec<(u64, f64, String)> =
            vec![(9, 6.0, "segment_00009.ts".to_string())];
        assert!(super::extend_video_timeline(&cached, &jumped).is_none());
    }

    /// A recorded title starts ffmpeg on its first segment request, and moves
    /// it only when the client jumps outside what the current run has buffered.
    #[test]
    fn a_recorded_transcode_starts_on_the_first_segment_and_follows_seeks() {
        use super::TranscodeState::{Complete, Error, Running, Starting};
        // Nothing has started, or the last run ended: start at this segment.
        assert!(super::transcode_needs_restart(
            false, &Starting, None, 0, 0, 6
        ));
        assert!(super::transcode_needs_restart(
            false, &Complete, None, 0, 0, 6
        ));
        assert!(super::transcode_needs_restart(
            false,
            &Error("x".into()),
            None,
            0,
            0,
            6
        ));
        // Already running and buffering its first segment: wait for it.
        // A run the fMP4 playlist started at the resume position (segment
        // 541) is buffering: its own segments wait, segment 0 (Safari asks
        // for it before seeking) or one far ahead restarts at once.
        assert!(!super::transcode_needs_restart(
            false, &Running, None, 541, 541, 6
        ));
        assert!(!super::transcode_needs_restart(
            false, &Running, None, 541, 543, 6
        ));
        assert!(super::transcode_needs_restart(
            false, &Running, None, 541, 0, 6
        ));
        assert!(super::transcode_needs_restart(
            false, &Running, None, 541, 560, 6
        ));
        assert!(!super::transcode_needs_restart(
            false, &Running, None, 0, 0, 6
        ));
        // Inside the retained window (24 s at 6 s segments): wait.
        assert!(!super::transcode_needs_restart(
            false,
            &Running,
            Some(10),
            0,
            14,
            6
        ));
        // Behind the current position, or more than 24 s ahead: restart there.
        assert!(super::transcode_needs_restart(
            false,
            &Running,
            Some(10),
            0,
            9,
            6
        ));
        assert!(super::transcode_needs_restart(
            false,
            &Running,
            Some(10),
            0,
            15,
            6
        ));
        // A live segment request never restarts ffmpeg: its playlist follows
        // what ffmpeg writes, and restarting wipes the retained window.
        assert!(!super::transcode_needs_restart(
            true,
            &Running,
            Some(10),
            0,
            9,
            6
        ));
        assert!(!super::transcode_needs_restart(
            true,
            &Running,
            Some(10),
            0,
            15,
            6
        ));
    }

    /// A `copy` request means copy: burning a subtitle in needs a video
    /// re-encode, so an AirPlay/HTML5 client that asked for the original
    /// streams would be handed a full transcode its receiver cannot play.
    #[test]
    fn a_copy_request_is_never_reencoded_to_burn_a_subtitle_in() {
        assert!(!super::burn_subtitle_requested("copy", true));
        assert!(!super::burn_subtitle_requested("Copy", true));
        assert!(!super::burn_subtitle_requested("copy", false));
        // A client that asked for an encode still gets its subtitle burned in.
        assert!(super::burn_subtitle_requested("h264", true));
        assert!(!super::burn_subtitle_requested("h264", false));
    }

    #[test]
    fn subtitle_rendition_plan_matches_jellyfin_trigger_semantics() {
        // Explicit Hls method: renditions on, selected track is DEFAULT.
        assert_eq!(
            super::subtitle_rendition_plan(true, false, Some(2), false, false, true),
            Some(Some(2))
        );
        // Profile-declared Hls is the same method negotiated earlier.
        assert_eq!(
            super::subtitle_rendition_plan(false, true, Some(2), false, false, true),
            Some(Some(2))
        );
        // Manifest-triggered (a subtitle picked, no Hls method): renditions
        // on, but nothing is DEFAULT — the player picks.
        assert_eq!(
            super::subtitle_rendition_plan(false, false, Some(2), false, false, true),
            Some(None)
        );
        // Nothing picked and no Hls method: no renditions.
        assert_eq!(
            super::subtitle_rendition_plan(false, false, None, false, false, true),
            None
        );
        // The -1 "off" sentinel is filtered by callers before the
        // plan, so it reads as no selection here.
        assert_eq!(
            super::subtitle_rendition_plan(false, false, None, false, false, true),
            None
        );
        // Live and burned-in sessions never carry renditions, and the
        // operator kill-switch wins over every trigger.
        assert_eq!(
            super::subtitle_rendition_plan(true, true, Some(2), false, true, true),
            None
        );
        assert_eq!(
            super::subtitle_rendition_plan(true, true, Some(2), true, false, true),
            None
        );
        assert_eq!(
            super::subtitle_rendition_plan(true, true, Some(2), false, false, false),
            None
        );
    }

    #[test]
    fn only_a_different_burned_in_subtitle_restarts_the_transcode() {
        // The same playlist URL again.
        assert!(!super::burned_subtitle_changed(
            true,
            Some(3),
            true,
            Some(3)
        ));
        assert!(!super::burned_subtitle_changed(false, None, false, None));
        // An index that is not burned in changes nothing.
        assert!(!super::burned_subtitle_changed(
            false,
            Some(2),
            false,
            Some(5)
        ));
        // Another track, or burning one in or out.
        assert!(super::burned_subtitle_changed(true, Some(3), true, Some(4)));
        assert!(super::burned_subtitle_changed(false, None, true, Some(3)));
        assert!(super::burned_subtitle_changed(true, Some(3), false, None));
    }

    #[test]
    fn a_missing_live_segment_is_not_held_for_a_minute() {
        // A player's segment request times out in seconds; a live segment
        // that is not there will not appear, so holding it longer loses the
        // reply the player needed to reload and resume.
        assert_eq!(super::segment_wait(true).as_secs(), 3);
        // A stalled VOD encoder is still worth waiting out.
        assert_eq!(super::segment_wait(false).as_secs(), 60);
    }

    #[test]
    fn vod_hls_source_reencodes_copied_audio_to_aac() {
        let hls = VideoContainer::Other("hls".to_string());
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                Some(&hls),
                Some("aac"),
                Ts,
                &"copy".into(),
                None,
                false
            ),
            CodecTarget::from("aac")
        );
        let hls_upper = VideoContainer::Other("HLS".to_string());
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                Some(&hls_upper),
                Some("aac"),
                Ts,
                &"copy".into(),
                None,
                false
            ),
            CodecTarget::from("aac")
        );
    }

    #[test]
    fn hls_audio_normalization_preserves_compatible_copy_paths() {
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                Some(&VideoContainer::Mp4),
                Some("aac"),
                Ts,
                &"copy".into(),
                None,
                false
            ),
            CodecTarget::from("copy")
        );
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                Some("ac3"),
                Ts,
                &"copy".into(),
                None,
                false
            ),
            CodecTarget::from("copy")
        );
        let hls = VideoContainer::Other("hls".to_string());
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                Some(&hls),
                Some("aac"),
                Ts,
                &"ac3".into(),
                None,
                false
            ),
            CodecTarget::from("ac3")
        );
    }

    #[test]
    fn ts_incompatible_audio_copy_resolves_to_aac() {
        for codec in ["truehd", "flac", "pcm_s16le"] {
            assert_eq!(
                super::resolve_hls_audio_codec(
                    false,
                    None,
                    Some(codec),
                    Ts,
                    &"copy".into(),
                    None,
                    false
                ),
                CodecTarget::from("aac")
            );
        }
    }

    #[test]
    fn fmp4_segments_copy_flac_but_not_truehd_or_pcm() {
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                Some("flac"),
                Fmp4,
                &"copy".into(),
                None,
                false
            ),
            CodecTarget::from("copy")
        );
        for codec in ["truehd", "pcm_s16le"] {
            assert_eq!(
                super::resolve_hls_audio_codec(
                    false,
                    None,
                    Some(codec),
                    Fmp4,
                    &"copy".into(),
                    None,
                    false
                ),
                CodecTarget::from("aac")
            );
        }
    }

    #[test]
    fn live_channel_forces_aac_over_copy() {
        assert_eq!(
            super::resolve_hls_audio_codec(
                true,
                None,
                Some("aac"),
                Ts,
                &"copy".into(),
                None,
                false
            ),
            CodecTarget::from("aac")
        );
        assert_eq!(
            super::resolve_hls_audio_codec(
                true,
                None,
                Some("aac"),
                Ts,
                &"aac".into(),
                None,
                false
            ),
            CodecTarget::from("aac")
        );
        assert_eq!(
            super::resolve_hls_audio_codec(
                true,
                None,
                Some("aac"),
                Ts,
                &"ac3".into(),
                None,
                false
            ),
            CodecTarget::from("ac3")
        );
    }

    #[test]
    fn resumed_ts_hls_uses_ffmpeg_variant_playlist() {
        assert!(!super::should_serve_ffmpeg_variant_playlist(
            false, false, 0
        ));
        assert!(!super::should_serve_ffmpeg_variant_playlist(
            false, false, 1
        ));
        // fMP4 now also uses synthetic VOD playlist — full seek bar from the start.
        assert!(!super::should_serve_ffmpeg_variant_playlist(false, true, 0));
        assert!(super::should_serve_ffmpeg_variant_playlist(true, false, 0));
    }

    /// After a probe fallback the client may still name the stream whose
    /// probe failed. The HLS session must follow PlaybackInfo's selection
    /// like the static stream endpoint does, or it runs on a stream with no
    /// probe data and advertises the wrong codec (avc1 + TS for HEVC).
    #[tokio::test]
    async fn hls_session_follows_playback_info_selection() {
        use http::header::HeaderValue;

        use crate::integration_test::{
            auth_header_with_token, authenticated_server, seed_probe_fallback,
        };

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let fixture = seed_probe_fallback(ctx, &token, "hls-selection", "hevc").await;
        let (owner, rejected) = (&fixture.owner, &fixture.rejected);

        let response = server
            .get(&format!(
                "/videos/{}/master.m3u8?MediaSourceId={}&PlaySessionId=hls-selection",
                owner.id, rejected.id
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await;
        response.assert_status_ok();
        let playlist = response.text();
        assert!(playlist.contains("hvc1."), "{playlist}");
        assert!(!playlist.contains("avc1"), "{playlist}");

        let session = ctx
            .sessions
            .get_transcode("hls-selection")
            .expect("HLS session");
        let session = session
            .read()
            .await;
        assert_eq!(
            session.input_url,
            fixture
                .fallback_path
                .to_string_lossy()
        );
        assert_eq!(
            session
                .source_video_codec
                .as_deref(),
            Some("hevc")
        );
        drop(session);
        ctx.sessions
            .stop_transcode("hls-selection")
            .await;
    }

    /// The transcoding URL's size limit is kept on the session: the VOD
    /// playlist's segment URLs carry only the play session id, and the
    /// transcode starts on the first segment request (and again on a seek),
    /// so a 1080p TV was sent the 4K source's size.
    #[tokio::test]
    async fn hls_session_keeps_the_transcode_size_limit() {
        use http::header::HeaderValue;

        use crate::integration_test::{
            auth_header_with_token, authenticated_server, seed_probe_fallback,
        };

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let fixture = seed_probe_fallback(ctx, &token, "hls-size", "hevc").await;
        let owner = &fixture.owner;

        server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-size&VideoCodec=h264&MaxWidth=1920&MaxHeight=1080",
                owner.id
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await
            .assert_status_ok();

        let session = ctx
            .sessions
            .get_transcode("hls-size")
            .expect("HLS session");
        let stored = {
            let session = session
                .read()
                .await;
            (session.max_width, session.max_height)
        };
        assert_eq!(stored, (Some(1920), Some(1080)));
        ctx.sessions
            .stop_transcode("hls-size")
            .await;
    }

    /// An HLS source can carry subtitle renditions ffprobe never reports. The
    /// master we serve must still advertise them, through our own routes, and
    /// the token-bearing upstream URI must not reach the client. Our rendition
    /// and segment routes forward the upstream playlists, keeping the token
    /// when a relative segment URI has to inherit it from its playlist, and
    /// serve what the master advertised even after the provider reorders its
    /// rendition list.
    #[tokio::test]
    async fn master_advertises_the_sources_hls_subtitle_renditions() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        use axum::{extract::Query, response::IntoResponse};
        use http::{StatusCode, header::HeaderValue};

        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use remux_sdks::remux::{MediaStream, MediaStreamType};

        let (server, guard, token) = authenticated_server().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        let reordered = Arc::new(AtomicBool::new(false));
        let master = {
            let reordered = reordered.clone();
            move || {
                // After the "reorder", the labels are swapped too: matching
                // by attributes alone would then pick the wrong URL, so only
                // the snapshot can still serve English under index 2.
                let (english_name, french_name) = if reordered.load(Ordering::SeqCst) {
                    ("Français", "English")
                } else {
                    ("English", "Français")
                };
                let english = format!(
                    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{english_name}\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"en\",URI=\"http://{addr}/hls/12147/subs-en.m3u8?token=s3cret\"\n"
                );
                let french = format!(
                    "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{french_name}\",DEFAULT=NO,AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"fr\",URI=\"http://{addr}/hls/12147/subs-fr.m3u8?token=s3cret\"\n"
                );
                let renditions = if reordered.load(Ordering::SeqCst) {
                    format!("{french}{english}")
                } else {
                    format!("{english}{french}")
                };
                format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n{renditions}\
                     #EXT-X-STREAM-INF:BANDWIDTH=5000000,SUBTITLES=\"subs\"\n\
                     http://{addr}/hls/12147/video.m3u8?token=s3cret\n"
                )
            }
        };
        let playlist = |prefix: &'static str, sequence: u64| {
            move || async move {
                // A relative segment URI: the token lives on the playlist URL
                // and must be inherited when resolving.
                format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n\
                     #EXT-X-MEDIA-SEQUENCE:{sequence}\n#EXTINF:4.000,\n\
                     {prefix}{sequence}.vtt\n#EXT-X-ENDLIST\n"
                )
            }
        };
        let segment = |name: &'static str| {
            move |Query(q): Query<std::collections::HashMap<String, String>>| async move {
                if q.get("token")
                    .map(String::as_str)
                    == Some("s3cret")
                {
                    format!("WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n{name}\n")
                        .into_response()
                } else {
                    (StatusCode::NOT_FOUND, "no token").into_response()
                }
            }
        };
        tokio::spawn(async move {
            let app = axum::Router::new()
                .route(
                    "/channel/master.m3u8",
                    axum::routing::get(move || {
                        let master = master();
                        async move { master }
                    }),
                )
                .route(
                    "/hls/12147/subs-en.m3u8",
                    axum::routing::get(playlist("seg-en", 5)),
                )
                .route(
                    "/hls/12147/subs-fr.m3u8",
                    axum::routing::get(playlist("seg-fr", 7)),
                )
                .route(
                    "/hls/12147/seg-en5.vtt",
                    axum::routing::get(segment("hello")),
                )
                .route(
                    "/hls/12147/seg-fr7.vtt",
                    axum::routing::get(segment("bonjour")),
                );
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let mut media = crate::integration_test::insert_test_source_with_container(
            &guard.0,
            crate::db::MediaKind::TvChannel,
            remux_sdks::remux::VideoContainer::Other("hls".to_string()),
        )
        .await;
        media.stream_info = Some(crate::stream::StreamInfo {
            descriptor: crate::stream::StreamDescriptor::http(format!(
                "http://{addr}/channel/master.m3u8?token=s3cret"
            )),
            ..Default::default()
        });
        for (index, language, title) in [(2, "en", "English"), (3, "fr", "Français")] {
            media
                .probe_data
                .as_mut()
                .unwrap()
                .media_streams
                .push(MediaStream {
                    type_: MediaStreamType::Subtitle,
                    index,
                    codec: Some("vtt".to_string()),
                    language: Some(language.to_string()),
                    title: Some(title.to_string()),
                    is_external: true,
                    delivery_method: Some(
                        remux_sdks::remux::SubtitleDeliveryMethod::Hls,
                    ),
                    ..Default::default()
                });
        }
        media
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        // French is the selected track, so it alone is DEFAULT (and therefore
        // AUTOSELECT); English stays listed but is never auto-enabled.
        let response = server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-subtitle-rendition&SubtitleStreamIndex=3",
                media.id
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await;
        response.assert_status_ok();
        let playlist = response.text();
        assert!(
            playlist.contains(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=NO,AUTOSELECT=NO,FORCED=NO,LANGUAGE=\"en\",URI=\"subs/upstream/2/subtitles.m3u8?PlaySessionId=hls-subtitle-rendition\""
            ),
            "{playlist}"
        );
        assert!(
            playlist.contains(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Français\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"fr\",URI=\"subs/upstream/3/subtitles.m3u8?PlaySessionId=hls-subtitle-rendition\""
            ),
            "{playlist}"
        );
        assert!(playlist.contains(",SUBTITLES=\"subs\""), "{playlist}");
        assert!(!playlist.contains("s3cret"), "{playlist}");

        // Switching tracks under the same session id moves DEFAULT with the
        // request, not with the session's construction-time field.
        let response = server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-subtitle-rendition&SubtitleStreamIndex=2",
                media.id
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await;
        response.assert_status_ok();
        let switched = response.text();
        assert!(
            switched.contains("NAME=\"English\",DEFAULT=YES,AUTOSELECT=YES"),
            "{switched}"
        );
        assert!(
            switched.contains("NAME=\"Français\",DEFAULT=NO,AUTOSELECT=NO"),
            "{switched}"
        );

        // The provider reorders its renditions and the cached master is
        // dropped: the snapshot still serves English under index 2.
        reordered.store(true, Ordering::SeqCst);
        crate::playback::hls_upstream::clear_master_cache(
            &guard
                .0
                .store,
        );
        // The video transcode has died; the rendition routes only need the
        // session's identity and the upstream, never ffmpeg.
        guard
            .0
            .sessions
            .get_transcode("hls-subtitle-rendition")
            .expect("HLS session")
            .write()
            .await
            .state =
            crate::playback::session::TranscodeState::Error("down".to_string());

        // The rendition playlist the client fetches next: its segments point
        // back at us by media sequence.
        let response = server
            .get(&format!(
                "/videos/{}/subs/upstream/2/subtitles.m3u8?PlaySessionId=hls-subtitle-rendition",
                media.id
            ))
            .await;
        response.assert_status_ok();
        let rendition = response.text();
        let segment_uri = rendition
            .lines()
            .find(|line| {
                !line.starts_with('#')
                    && !line
                        .trim()
                        .is_empty()
            })
            .unwrap_or_else(|| panic!("no segment in {rendition}"));
        assert!(
            segment_uri.contains("PlaySessionId=hls-subtitle-rendition"),
            "{rendition}"
        );
        let response = server
            .get(&format!(
                "/videos/{}/subs/upstream/3/subtitles.m3u8?PlaySessionId=hls-subtitle-rendition",
                media.id
            ))
            .await;
        response.assert_status_ok();
        assert!(
            response
                .text()
                .contains("Sub=7"),
            "the French rendition must stay French"
        );

        // And the segment itself, forwarded with the token the relative URI
        // inherited from the upstream playlist.
        let response = server
            .get(&format!(
                "/videos/{}/subs/upstream/2/{segment_uri}",
                media.id
            ))
            .await;
        response.assert_status_ok();
        assert_eq!(response.header("content-type"), "text/vtt; charset=utf-8");
        assert!(
            response
                .text()
                .contains("hello")
        );

        // Negative paths: no session, unknown session, unknown rendition,
        // unknown segment. The generated route no longer falls back to the
        // upstream proxy, so an unknown ordinal is simply not found.
        server
            .get(&format!("/videos/{}/subs/2/subtitles.m3u8", media.id))
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
        server
            .get(&format!(
                "/videos/{}/subs/2/subtitles.m3u8?PlaySessionId=unknown",
                media.id
            ))
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
        server
            .get(&format!(
                "/videos/{}/subs/99/subtitles.m3u8?PlaySessionId=hls-subtitle-rendition",
                media.id
            ))
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
        server
            .get(&format!(
                "/videos/{}/subs/upstream/2/segment/99.vtt?PlaySessionId=hls-subtitle-rendition&Sub=99",
                media.id
            ))
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);

        guard
            .0
            .sessions
            .stop_transcode("hls-subtitle-rendition")
            .await;
    }

    /// An episode whose metadata runtime ran past its file listed segments
    /// ffmpeg never wrote, and playback stalled short of the end. A probe far
    /// off the runtime (RemuxDB's record of another file) must not cut it short.
    #[tokio::test]
    async fn the_playlist_covers_exactly_the_probed_file() {
        use http::header::HeaderValue;

        use crate::integration_test::{
            auth_header_with_token, authenticated_server, insert_test_source,
        };

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        // The test source probes at 10 s.
        for (psid, runtime, expected_secs) in
            [("longer", 12, 10), ("another-file", 40, 40)]
        {
            let mut source = insert_test_source(ctx).await;
            source.runtime = Some(runtime);
            source
                .save(&ctx.db)
                .await
                .unwrap();
            server
                .get(&format!(
                    "/videos/{}/master.m3u8?PlaySessionId={}",
                    source.id, psid
                ))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .assert_status_ok();
            let session = ctx
                .sessions
                .get_transcode(psid)
                .expect("HLS session");
            assert_eq!(
                session
                    .read()
                    .await
                    .runtime_ticks,
                expected_secs * 10_000_000,
                "{psid}"
            );
        }
        ctx.sessions
            .stop_all()
            .await;
    }

    /// Renditions end to end: a selected embedded text track appears in
    /// the master as `EXT-X-MEDIA:TYPE=SUBTITLES`, its playlist covers
    /// the runtime in 30s segments, and segments serve the cues
    /// overlapping their window rebased to window-local times.
    #[tokio::test]
    async fn hls_subtitle_renditions_are_served_for_a_selected_track() {
        use http::header::HeaderValue;

        use crate::integration_test::{auth_header_with_token, authenticated_server};
        use crate::{api, db};

        let ffmpeg = crate::tools::ffmpeg();
        if std::process::Command::new(&ffmpeg)
            .arg("-version")
            .output()
            .is_err()
            || std::process::Command::new(crate::tools::ffprobe())
                .arg("-version")
                .output()
                .is_err()
        {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let srt_path = dir
            .path()
            .join("subs.srt");
        std::fs::write(
            &srt_path,
            "1\n00:00:01,000 --> 00:00:02,000\nHello rendition\n\n\
             2\n00:00:35,000 --> 00:00:36,000\nSecond window\n\n\
             3\n00:01:00,000 --> 00:01:01,000\nLast window\n",
        )
        .unwrap();
        let fixture = dir
            .path()
            .join("movie.mkv");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=65:size=64x64:rate=5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=65",
                "-i",
            ])
            .arg(&srt_path)
            .args([
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "50",
                "-c:a",
                "aac",
                "-c:s",
                "srt",
                "-metadata:s:s:0",
                "language=eng",
            ])
            .arg(&fixture)
            .status()
            .unwrap();
        assert!(status.success());

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        // Embedded renditions extract through the subtitle cache, which
        // is gated on the owning addon's opt-in (see
        // `Media::allows_subtitle_extraction`).
        let addon_id = {
            use crate::addons::addon::Addon;
            use remux_sdks::{remux::AddonPresetRef, stremio::ResourceType};
            use uuid::Uuid;
            let now_addon = chrono::Utc::now().naive_utc();
            let addon = Addon {
                id: Uuid::new_v4(),
                name: "extraction-test-addon".to_string(),
                preset: AddonPresetRef {
                    kind: "opendal-local".to_string(),
                    config: serde_json::json!({}).into(),
                },
                resources: vec![ResourceType::Stream],
                types: None,
                enabled: true,
                priority: 0,
                system: false,
                is_default: false,
                http_redirect_stream: false,
                subtitle_extraction: true,
                probe_on_scan: false,
                service_filter: vec![],
                created_at: now_addon,
                updated_at: now_addon,
            };
            addon
                .insert(&ctx.db)
                .await
                .unwrap();
            addon.id
        };
        let now = chrono::Utc::now().naive_utc();
        let mut media = db::Media {
            title: "Rendition fixture".to_string(),
            kind: db::MediaKind::Stream,
            runtime: Some(65),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(fixture.clone()),
                filename: Some("movie.mkv".to_string()),
                addon_id: Some(addon_id),
                ..Default::default()
            }),
            probe_data: Some(api::MediaSourceInfo {
                container: Some(api::VideoContainer::Mkv),
                run_time_ticks: Some(65 * 10_000_000),
                media_streams: vec![
                    api::MediaStream {
                        codec: Some("h264".to_string()),
                        type_: api::MediaStreamType::Video,
                        index: 0,
                        width: Some(64),
                        height: Some(64),
                        ..Default::default()
                    },
                    api::MediaStream {
                        codec: Some("aac".to_string()),
                        type_: api::MediaStreamType::Audio,
                        index: 1,
                        ..Default::default()
                    },
                    api::MediaStream {
                        codec: Some("subrip".to_string()),
                        type_: api::MediaStreamType::Subtitle,
                        index: 2,
                        language: Some("eng".to_string()),
                        title: Some("English".to_string()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        media
            .save(&ctx.db)
            .await
            .unwrap();

        // With an explicit Hls method the master advertises the rendition,
        // defaulted to the selected track.
        let psid = "hls-subs-rendition";
        let master = server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId={psid}&SubtitleMethod=Hls&SubtitleStreamIndex=2&VideoCodec=copy&AudioCodec=copy",
                media.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        master.assert_status_ok();
        let master = master.text();
        assert!(
            master.contains("#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",DEFAULT=YES,FORCED=NO,AUTOSELECT=YES,URI=\"subs/0/subtitles.m3u8?PlaySessionId=hls-subs-rendition\",LANGUAGE=\"eng\""),
            "master: {master}"
        );
        assert!(master.contains(",SUBTITLES=\"subs\""), "master: {master}");

        // Start the A/V transcode on its first segment, as a player would.
        server
            .get(&format!(
                "/videos/{}/segment_00000.ts?PlaySessionId={psid}&runtimeTicks=0&actualSegmentLengthTicks=60000000",
                media.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .assert_status_ok();

        // The rendition playlist covers 65s in 30s + 30s + 5s segments.
        let playlist = server
            .get(&format!(
                "/videos/{}/subs/0/subtitles.m3u8?PlaySessionId={psid}",
                media.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        playlist.assert_status_ok();
        let playlist = playlist.text();
        assert!(playlist.contains("seg_00000.vtt"), "{playlist}");
        assert!(
            playlist.contains("#EXTINF:5.000000,\nseg_00002.vtt"),
            "{playlist}"
        );

        macro_rules! fetch_segment {
            ($name:literal) => {
                server
                    .get(&format!(
                        "/videos/{}/subs/0/{}?PlaySessionId={psid}",
                        media.id, $name
                    ))
                    .add_header(http::header::AUTHORIZATION, auth.clone())
                    .await
            };
        }
        let seg0 = fetch_segment!("seg_00000.vtt");
        seg0.assert_status_ok();
        let seg0 = seg0.text();
        assert!(seg0.contains("X-TIMESTAMP-MAP=MPEGTS:"), "{seg0}");
        assert!(seg0.contains(",LOCAL:00:00:00.000"), "{seg0}");
        assert!(
            seg0.contains("00:00:01.000 --> 00:00:02.000\nHello rendition"),
            "{seg0}"
        );
        assert!(!seg0.contains("Second window"), "{seg0}");

        let seg1 = fetch_segment!("seg_00001.vtt");
        seg1.assert_status_ok();
        let seg1 = seg1.text();
        assert!(
            seg1.contains("00:00:05.000 --> 00:00:06.000\nSecond window"),
            "{seg1}"
        );
        // Both segments come from the same ffmpeg run, so their probed
        // timestamp-map offsets must agree (and be the TS mux delay,
        // not Jellyfin's legacy 900000 or a clamped zero).
        let map_offset = |text: &str| -> i64 {
            text.lines()
                .find_map(|line| {
                    line.strip_prefix("X-TIMESTAMP-MAP=MPEGTS:")
                        .and_then(|rest| {
                            rest.split(',')
                                .next()
                        })
                        .and_then(|value| {
                            value
                                .parse()
                                .ok()
                        })
                })
                .expect("timestamp map header")
        };
        // Segment-local cues: each segment's map anchors its window
        // start, so consecutive windows' maps differ by exactly the
        // window length (within probe rounding), whatever the
        // keyframe snapping did to the video segment grid.
        let drift = map_offset(&seg1) - map_offset(&seg0);
        assert!(
            (drift - 30 * 90_000).abs() <= 90_000,
            "map drift {drift}: seg0={seg0} seg1={seg1}"
        );
        assert!(map_offset(&seg0) > 0, "seg0: {seg0}");
        assert!(!seg1.contains("Last window"), "{seg1}");

        let seg2 = fetch_segment!("seg_00002.vtt");
        seg2.assert_status_ok();
        assert!(
            seg2.text()
                .contains("Last window")
        );

        for name in ["seg_00003.vtt", "bogus.vtt"] {
            server
                .get(&format!(
                    "/videos/{}/subs/0/{name}?PlaySessionId={psid}",
                    media.id
                ))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .expect_failure()
                .await
                .assert_status(http::StatusCode::NOT_FOUND);
        }

        // Without a selected subtitle or an Hls method the master (a fresh
        // session) carries no renditions.
        let plain = server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-subs-plain&VideoCodec=copy&AudioCodec=copy",
                media.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        plain.assert_status_ok();
        assert!(
            !plain
                .text()
                .contains("EXT-X-MEDIA")
        );

        // That plain session was created without a trigger, so rendition
        // building was never attempted for it: a refetch that now asks
        // for renditions gains them in place, without recreating the
        // session (renditions are independent of the ffmpeg run).
        let created_at = ctx
            .sessions
            .get_transcode("hls-subs-plain")
            .expect("plain session")
            .read()
            .await
            .created_at;
        let refetch = server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-subs-plain&SubtitleMethod=Hls&SubtitleStreamIndex=2&VideoCodec=copy&AudioCodec=copy",
                media.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        refetch.assert_status_ok();
        assert!(
            refetch
                .text()
                .contains("EXT-X-MEDIA:TYPE=SUBTITLES"),
            "refetch with a trigger gains renditions in place"
        );
        let rebuilt_at = ctx
            .sessions
            .get_transcode("hls-subs-plain")
            .expect("plain session after refetch")
            .read()
            .await
            .created_at;
        assert_eq!(
            rebuilt_at, created_at,
            "renditions gained in place, session not recreated"
        );
        // A further refetch is stable: building was attempted now.
        server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-subs-plain&SubtitleMethod=Hls&SubtitleStreamIndex=2&VideoCodec=copy&AudioCodec=copy",
                media.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .assert_status_ok();
        assert_eq!(
            ctx.sessions
                .get_transcode("hls-subs-plain")
                .expect("plain session after second refetch")
                .read()
                .await
                .created_at,
            rebuilt_at
        );

        // The thrash case proper: a session created *with* a trigger but
        // where renditions legitimately come out empty (extraction not
        // allowed for this source — no opt-in add-on) must not be
        // recreated on refetch, however many times the master is asked.
        let mut gated = media.clone();
        gated.id = uuid::Uuid::new_v4();
        gated
            .stream_info
            .as_mut()
            .expect("stream info")
            .addon_id = None;
        gated
            .save(&ctx.db)
            .await
            .unwrap();
        let gated_master = server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-subs-gated&SubtitleMethod=Hls&SubtitleStreamIndex=2&VideoCodec=copy&AudioCodec=copy",
                gated.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        gated_master.assert_status_ok();
        assert!(
            !gated_master
                .text()
                .contains("EXT-X-MEDIA"),
            "extraction-gated source offers no embedded renditions"
        );
        let gated_created_at = ctx
            .sessions
            .get_transcode("hls-subs-gated")
            .expect("gated session")
            .read()
            .await
            .created_at;
        server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId=hls-subs-gated&SubtitleMethod=Hls&SubtitleStreamIndex=2&VideoCodec=copy&AudioCodec=copy",
                gated.id
            ))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .assert_status_ok();
        assert_eq!(
            ctx.sessions
                .get_transcode("hls-subs-gated")
                .expect("gated session after refetch")
                .read()
                .await
                .created_at,
            gated_created_at,
            "attempted-but-empty must not rebuild on refetch"
        );

        ctx.sessions
            .stop_all()
            .await;
    }

    use remux_sdks::remux::AudioCodec;

    #[test]
    fn copied_audio_the_client_does_not_list_is_reencoded() {
        let accepted = [AudioCodec::Aac, AudioCodec::Mp3, AudioCodec::Ac3];
        // DTS is not in the client's HLS profile: re-encode it.
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                Some("dts"),
                Ts,
                &"copy".into(),
                Some(&accepted),
                false
            ),
            CodecTarget::from("aac")
        );
        // AC3 is listed: still copied.
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                Some("ac3"),
                Ts,
                &"copy".into(),
                Some(&accepted),
                false
            ),
            CodecTarget::from("copy")
        );
        // No declared restriction (no profile, or an empty list), or no known
        // source codec: unchanged.
        for accepted in [None, Some(&[][..])] {
            assert_eq!(
                super::resolve_hls_audio_codec(
                    false,
                    None,
                    Some("dts"),
                    Ts,
                    &"copy".into(),
                    accepted,
                    false
                ),
                CodecTarget::from("copy")
            );
        }
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                None,
                Ts,
                &"copy".into(),
                Some(&accepted),
                false
            ),
            CodecTarget::from("copy")
        );
        // A codec the client doesn't list is re-encoded, even an unusual one.
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                Some("wmapro"),
                Ts,
                &"copy".into(),
                Some(&accepted),
                false
            ),
            CodecTarget::from("aac")
        );
        // An explicit transcode request is never turned back into a copy.
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                Some("dts"),
                Ts,
                &"aac".into(),
                Some(&accepted),
                false
            ),
            CodecTarget::from("aac")
        );
    }

    #[test]
    fn webos_style_profiles_get_hevc_in_ts_and_fmp4_profiles_do_not() {
        let profile =
            |containers: &[(&str, &str)]| -> remux_sdks::remux::DeviceProfile {
                serde_json::from_value(serde_json::json!({
                "TranscodingProfiles": containers.iter().map(|(c, v)| serde_json::json!({
                    "Type": "Video", "Protocol": "hls", "Container": c, "VideoCodec": v,
                })).collect::<Vec<_>>()
            }))
            .unwrap()
            };
        // webOS/Tizen default: TS lists hevc, no fMP4 profile.
        assert!(crate::playback::session::client_wants_hevc_in_ts(&profile(
            &[("ts", "h264,hevc")]
        )));
        // The user ticked "Prefer fMP4-HLS": both are declared.
        assert!(!crate::playback::session::client_wants_hevc_in_ts(
            &profile(&[("mp4", "av1,hevc,h264"), ("ts", "h264,hevc"),])
        ));
        // Safari/Chrome: fMP4 with hevc, TS without it.
        assert!(!crate::playback::session::client_wants_hevc_in_ts(
            &profile(&[("mp4", "av1,hevc,h264"), ("ts", "h264"),])
        ));
        // TS without hevc, or no HLS profile at all, keeps the fMP4 default.
        assert!(!crate::playback::session::client_wants_hevc_in_ts(
            &profile(&[("ts", "h264")])
        ));
        assert!(!crate::playback::session::client_wants_hevc_in_ts(
            &Default::default()
        ));
    }

    #[test]
    fn a_non_hls_profile_does_not_move_hevc_to_ts() {
        let profile: remux_sdks::remux::DeviceProfile =
            serde_json::from_value(serde_json::json!({
                "TranscodingProfiles": [{
                    "Type": "Video", "Protocol": "http", "Container": "ts",
                    "VideoCodec": "hevc",
                }]
            }))
            .unwrap();
        assert!(!crate::playback::session::client_wants_hevc_in_ts(&profile));
    }

    #[test]
    fn hls_profile_prefers_the_hls_transcoding_profile() {
        use remux_sdks::remux::{
            DeviceProfile, DlnaProfileType, TranscodingProfile, TranscodingProtocol,
        };
        let profile = |protocol, codecs: Vec<AudioCodec>| TranscodingProfile {
            type_: Some(DlnaProfileType::Video),
            protocol: Some(protocol),
            audio_codec: Some(codecs),
            ..Default::default()
        };
        let device = DeviceProfile {
            transcoding_profiles: vec![
                profile(TranscodingProtocol::Http, vec![AudioCodec::Dts]),
                profile(TranscodingProtocol::Hls, vec![AudioCodec::Aac]),
            ],
            ..Default::default()
        };
        assert_eq!(
            super::hls_transcoding_profile(&device, super::SegmentContainer::Ts)
                .and_then(|p| p
                    .audio_codec
                    .clone()),
            Some(vec![AudioCodec::Aac])
        );
    }

    #[test]
    fn transcoding_profile_reads_the_string_channel_cap() {
        let profile: remux_sdks::remux::DeviceProfile =
            serde_json::from_value(serde_json::json!({
                "TranscodingProfiles": [{
                    "Type": "Video",
                    "Protocol": "hls",
                    "Container": "ts",
                    "AudioCodec": "aac,ac3",
                    "MaxAudioChannels": "6"
                }]
            }))
            .unwrap();
        let hls = super::hls_transcoding_profile(&profile, super::SegmentContainer::Ts)
            .unwrap();
        assert_eq!(hls.max_audio_channels, Some(6));
        assert_eq!(
            hls.audio_codec,
            Some(vec![AudioCodec::Aac, AudioCodec::Ac3])
        );
    }

    fn profile_with_codec_limit() -> remux_sdks::remux::DeviceProfile {
        serde_json::from_value(serde_json::json!({
            "TranscodingProfiles": [
                {"Type": "Video", "Protocol": "hls", "Container": "mp4",
                 "AudioCodec": "aac", "MaxAudioChannels": "6"},
                {"Type": "Video", "Protocol": "hls", "Container": "ts",
                 "AudioCodec": "aac,mp3", "MaxAudioChannels": "6"}
            ],
            "CodecProfiles": [{
                "Type": "VideoAudio",
                "Codec": "aac",
                "Conditions": [{
                    "Condition": "LessThanEqual",
                    "Property": "AudioChannels",
                    "Value": "2",
                    "IsRequired": false
                }]
            }]
        }))
        .unwrap()
    }

    #[test]
    fn hls_profile_matches_the_segment_container() {
        let profile = profile_with_codec_limit();
        let ts = super::hls_transcoding_profile(&profile, super::SegmentContainer::Ts)
            .unwrap();
        assert_eq!(ts.audio_codec, Some(vec![AudioCodec::Aac, AudioCodec::Mp3]));
        let mp4 =
            super::hls_transcoding_profile(&profile, super::SegmentContainer::Fmp4)
                .unwrap();
        assert_eq!(mp4.audio_codec, Some(vec![AudioCodec::Aac]));
    }

    #[test]
    fn output_codec_channel_limits_narrow_the_profile_cap() {
        let profile = profile_with_codec_limit();
        let tp = super::hls_transcoding_profile(&profile, super::SegmentContainer::Ts);
        assert_eq!(super::hls_client_max_channels(&profile, tp, "aac"), Some(2));
        // The limit is for AAC only.
        assert_eq!(super::hls_client_max_channels(&profile, tp, "ac3"), Some(6));
        let none = super::hls_client_max_channels(&profile, None, "aac");
        assert_eq!(none, None);
    }

    #[test]
    fn an_unrecognised_source_codec_is_not_copied_to_a_client_with_an_allowlist() {
        let accepted = [AudioCodec::Aac];
        assert!(!super::client_accepts_audio(
            Some("mystery"),
            Some(&accepted)
        ));
        assert!(super::client_accepts_audio(Some("mystery"), None));
        assert!(super::client_accepts_audio(None, Some(&accepted)));
    }

    fn transcode_for_test(
        dir: &std::path::Path,
        audio_index: Option<i32>,
    ) -> std::sync::Arc<tokio::sync::RwLock<crate::playback::session::TranscodeSession>>
    {
        crate::playback::session::TranscodeSession::new(
            "ps".into(),
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            "http://example.invalid/video".into(),
            dir.to_path_buf(),
            "copy".into(),
            "aac".into(),
            audio_index,
            None,
            false,
            6,
            Default::default(),
            0,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[tokio::test]
    async fn concurrent_audio_switches_restart_the_session_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir()
            .join(format!("remux-hls-switch-{}", std::process::id()));
        let sessions = std::sync::Arc::new(
            crate::playback_session::PlaybackSessionManager::new(&dir),
        );
        let locks = std::sync::Arc::new(crate::keyed_lock::KeyedLock::<String>::new());
        sessions
            .attach_transcode(
                "ps",
                "device",
                transcode_for_test(&dir.join("old"), Some(1)),
            )
            .await;
        let created = std::sync::Arc::new(AtomicUsize::new(0));

        // Every request takes the create lock, restarts on a switch and builds
        // a session only when none is left, as `create_hls_session` does.
        let request = |new_dir: std::path::PathBuf| {
            let (sessions, locks, created) =
                (sessions.clone(), locks.clone(), created.clone());
            tokio::spawn(async move {
                let _guard = locks
                    .lock("ps".to_string())
                    .await;
                super::restart_on_audio_switch(&sessions, "ps", Some(2)).await;
                if sessions
                    .get_transcode("ps")
                    .is_none()
                {
                    created.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    sessions
                        .attach_transcode(
                            "ps",
                            "device",
                            transcode_for_test(&new_dir, Some(2)),
                        )
                        .await;
                }
            })
        };
        let all = (0..8).map(|i| request(dir.join(format!("new{i}"))));
        for task in all.collect::<Vec<_>>() {
            task.await
                .unwrap();
        }

        assert_eq!(created.load(Ordering::SeqCst), 1);
        let current = sessions
            .get_transcode("ps")
            .unwrap();
        assert_eq!(
            current
                .read()
                .await
                .audio_stream_index,
            Some(2)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fmp4_starts_with_the_playlist_and_ts_with_the_first_segment() {
        // A recorded TS session waits for its first segment request, which is
        // where it starts; live and fMP4 start with the playlist request.
        assert!(!super::starts_on_playlist(false, false));
        assert!(super::starts_on_playlist(false, true));
        assert!(super::starts_on_playlist(true, false));
        assert!(super::starts_on_playlist(true, true));
    }

    #[test]
    fn init_segment_waits_as_long_as_a_media_segment_and_at_least_10_s() {
        use std::time::Duration;
        // VOD: a torrent can take longer than 10 s to deliver its first
        // bytes, and a 404 for init.mp4 makes the web client start over.
        assert_eq!(super::init_wait(false), super::segment_wait(false));
        assert!(super::init_wait(false) > Duration::from_secs(10));
        assert_eq!(super::init_wait(true), Duration::from_secs(10));
    }

    #[test]
    fn requested_and_profile_caps_combine_to_the_lower() {
        assert_eq!(super::min_cap(Some(6), Some(2)), Some(2));
        assert_eq!(super::min_cap(None, Some(2)), Some(2));
        assert_eq!(super::min_cap(Some(6), None), Some(6));
        assert_eq!(super::min_cap(None, None), None);
    }

    #[test]
    fn a_client_without_an_hls_profile_declares_no_audio_allowlist() {
        let profile: remux_sdks::remux::DeviceProfile =
            serde_json::from_value(serde_json::json!({
                "TranscodingProfiles": [{
                    "Type": "Video",
                    "Protocol": "http",
                    "Container": "mkv",
                    "AudioCodec": "dts,aac"
                }]
            }))
            .unwrap();
        assert!(
            super::hls_transcoding_profile(&profile, super::SegmentContainer::Ts)
                .is_none()
        );
    }

    #[test]
    fn copy_is_refused_when_the_source_exceeds_a_codec_channel_limit() {
        let profile = profile_with_codec_limit();
        assert_eq!(super::hls_codec_channel_limit(&profile, "aac"), Some(2));
        assert_eq!(super::hls_codec_channel_limit(&profile, "ac3"), None);
        // A 5.1 AAC source can't be copied for a client limited to stereo AAC.
        assert_eq!(
            super::resolve_hls_audio_codec(
                false,
                None,
                Some("aac"),
                Ts,
                &"copy".into(),
                None,
                true
            ),
            CodecTarget::from("aac")
        );
    }

    #[test]
    fn a_cap_of_six_lets_5_1_pass_through_but_nothing_larger() {
        use crate::playback::decision::audio_is_passthrough;
        let cap = super::hls_channel_cap(Some(6));
        assert!(audio_is_passthrough(
            "aac",
            Some("aac"),
            Some(6),
            None,
            Some(cap),
            None
        ));
        assert!(!audio_is_passthrough(
            "aac",
            Some("aac"),
            Some(8),
            None,
            Some(cap),
            None
        ));
        // No declared cap is stereo, as before.
        let stereo = super::hls_channel_cap(None);
        assert!(!audio_is_passthrough(
            "aac",
            Some("aac"),
            Some(6),
            None,
            Some(stereo),
            None
        ));
    }

    #[tokio::test]
    async fn unchanged_segments_answer_a_matching_etag_with_304() {
        let path = std::env::temp_dir()
            .join(format!("remux-hls-etag-{}.m4s", std::process::id()));
        std::fs::write(&path, b"segment").unwrap();
        let first = super::serve_file_with_length(&path, "video/mp4", None)
            .await
            .unwrap();
        assert_eq!(first.status(), axum::http::StatusCode::OK);
        assert_eq!(first.headers()["Cache-Control"], "no-cache");
        let etag = first.headers()["ETag"]
            .to_str()
            .unwrap()
            .to_owned();
        let again = super::serve_file_with_length(&path, "video/mp4", Some(&etag))
            .await
            .unwrap();
        assert_eq!(again.status(), axum::http::StatusCode::NOT_MODIFIED);
        // A rewritten file (restarted transcode) no longer matches.
        std::fs::write(&path, b"a different segment").unwrap();
        let rewritten = super::serve_file_with_length(&path, "video/mp4", Some(&etag))
            .await
            .unwrap();
        assert_eq!(rewritten.status(), axum::http::StatusCode::OK);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn etag_matching_handles_lists_weak_tags_and_wildcards() {
        assert!(super::etag_matches(Some("\"a\", \"b\""), "\"b\""));
        assert!(super::etag_matches(Some("W/\"a\""), "\"a\""));
        assert!(super::etag_matches(Some("*"), "\"a\""));
        assert!(!super::etag_matches(Some("\"a\""), "\"b\""));
        assert!(!super::etag_matches(None, "\"a\""));
    }

    #[test]
    fn transcoded_audio_keeps_the_source_layout_up_to_the_client_cap() {
        // Copy has no channel count.
        assert_eq!(
            super::hls_audio_channels(&"copy".into(), Some(6), Some(6)),
            None
        );
        // No declared cap or unknown source: stereo, as before.
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), Some(6), None),
            Some(2)
        );
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), None, Some(6)),
            Some(2)
        );
        // An unknown source layout still respects a mono-only client.
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), None, Some(1)),
            Some(1)
        );
        // 5.1 DTS for a client that takes 6 channels stays 5.1.
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), Some(6), Some(6)),
            Some(6)
        );
        // Never upmixes, never exceeds the cap or 6.
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), Some(2), Some(6)),
            Some(2)
        );
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), Some(8), Some(6)),
            Some(6)
        );
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), Some(8), Some(8)),
            Some(6)
        );
        assert_eq!(
            super::hls_audio_channels(&"aac".into(), Some(6), Some(2)),
            Some(2)
        );
    }

    #[test]
    fn rendition_matching_normalizes_languages_and_refuses_ambiguity() {
        use crate::playback::hls_master::SubtitleRendition;
        use remux_sdks::remux::{MediaStream, MediaStreamType};
        let rendition = |name: &str, language: &str| SubtitleRendition {
            group_id: Some("subs".to_string()),
            name: Some(name.to_string()),
            language: Some(language.to_string()),
            is_default: false,
            is_forced: false,
            uri: "x.m3u8".to_string(),
        };
        let renditions = vec![
            rendition("English", "eng"),
            rendition("French", "fre"),
            rendition("French (forced)", "fra"),
        ];
        let stream = |language: &str, title: Option<&str>| MediaStream {
            type_: MediaStreamType::Subtitle,
            language: Some(language.to_string()),
            title: title.map(str::to_string),
            ..Default::default()
        };
        // "fre" is normalised to "fra" on both sides.
        assert_eq!(
            super::match_rendition(&renditions, &stream("en", None))
                .unwrap()
                .name
                .as_deref(),
            Some("English")
        );
        // Two French renditions: a language alone is ambiguous.
        assert!(super::match_rendition(&renditions, &stream("fr", None)).is_none());
        // A title disambiguates.
        assert_eq!(
            super::match_rendition(&renditions, &stream("fr", Some("French (forced)")))
                .unwrap()
                .name
                .as_deref(),
            Some("French (forced)")
        );
    }

    #[test]
    fn an_hls_rendition_is_never_a_burn_candidate() {
        use remux_sdks::remux::{
            MediaSourceInfo, MediaStream, MediaStreamType, SubtitleDeliveryMethod,
        };
        let probe = MediaSourceInfo {
            media_streams: vec![
                MediaStream {
                    type_: MediaStreamType::Subtitle,
                    index: 2,
                    delivery_method: Some(SubtitleDeliveryMethod::Hls),
                    ..Default::default()
                },
                MediaStream {
                    type_: MediaStreamType::Subtitle,
                    index: 3,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert!(super::is_hls_subtitle(Some(&probe), Some(2)));
        assert!(!super::is_hls_subtitle(Some(&probe), Some(3)));
        assert!(!super::is_hls_subtitle(Some(&probe), None));
        assert!(!super::is_hls_subtitle(None, Some(2)));
    }

    #[test]
    fn audio_ordinal_counts_only_audio_streams() {
        use remux_sdks::remux::{MediaSourceInfo, MediaStream, MediaStreamType};
        let stream = |type_: MediaStreamType, index: i64| MediaStream {
            type_,
            index,
            ..Default::default()
        };
        let probe = MediaSourceInfo {
            media_streams: vec![
                stream(MediaStreamType::Subtitle, 0),
                stream(MediaStreamType::Video, 1),
                stream(MediaStreamType::Audio, 2),
                stream(MediaStreamType::Audio, 3),
            ],
            ..Default::default()
        };
        assert_eq!(
            super::audio_stream_ordinal(Some(&probe), Some(&probe.media_streams[2])),
            Some(0)
        );
        assert_eq!(
            super::audio_stream_ordinal(Some(&probe), Some(&probe.media_streams[3])),
            Some(1)
        );
        assert_eq!(
            super::audio_stream_ordinal(None, Some(&probe.media_streams[2])),
            None
        );
        assert_eq!(super::audio_stream_ordinal(Some(&probe), None), None);
    }

    #[test]
    fn switching_audio_track_is_detected_only_for_a_named_different_track() {
        assert!(super::audio_track_changed(Some(1), None, Some(3)));
        assert!(super::audio_track_changed(None, None, Some(3)));
        assert!(!super::audio_track_changed(Some(3), None, Some(3)));
        // The request doesn't name a track (or uses the -1 "unset" sentinel).
        assert!(!super::audio_track_changed(Some(1), None, None));
        // Naming the default track of a session that started without one is
        // not a switch; naming another still is.
        assert!(!super::audio_track_changed(None, Some(1), Some(1)));
        assert!(super::audio_track_changed(None, Some(1), Some(2)));
        assert!(!super::audio_track_changed(Some(1), None, Some(-1)));
    }

    /// A real upstream server for the subtitle segment tests, and the
    /// rendition source that reads it.
    async fn subtitle_source(app: axum::Router) -> (super::RenditionSource, url::Url) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let playlist_url =
            url::Url::parse(&format!("http://{addr}/subs.m3u8")).unwrap();
        let upstream = crate::playback::hls_upstream::HlsUpstream::new(
            playlist_url.as_str(),
            std::collections::HashMap::new(),
        )
        .unwrap();
        (
            super::RenditionSource {
                url: playlist_url.clone(),
                upstream,
                segment_container: Ts,
                is_live: true,
                output_dir: std::path::PathBuf::new(),
                start_time_secs: 0,
            },
            playlist_url,
        )
    }

    fn subtitle_playlist(segments: &[(u64, &str)]) -> String {
        let mut out = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:4\n");
        if let Some((first, _)) = segments.first() {
            out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{first}\n"));
        }
        for (_, uri) in segments {
            out.push_str(&format!("#EXTINF:4.000,\n{uri}\n"));
        }
        out
    }

    /// A fragment our playlist listed but the upstream window dropped (404)
    /// must not fail the rendition: it is skipped, and an all-gone slot is a
    /// valid cue-less WebVTT segment.
    #[tokio::test]
    async fn a_listed_segment_gone_upstream_serves_an_empty_webvtt() {
        let app = axum::Router::new().route(
            "/gone.vtt",
            axum::routing::get(|| async { (axum::http::StatusCode::NOT_FOUND, "") }),
        );
        let (source, playlist_url) = subtitle_source(app).await;
        let store = remux_utils::Store::new(64);
        let playlist = (subtitle_playlist(&[(392, "gone.vtt")]), playlist_url);
        // 390 is below the window: scrolled out, skipped like the gone body.
        let bodies =
            super::subtitle_segment_bodies(&store, &source, &playlist, &[390, 392])
                .await
                .unwrap();
        assert!(bodies.is_empty(), "{bodies:?}");
        // 999 was never listed upstream: still a bad request.
        assert!(
            super::subtitle_segment_bodies(&store, &source, &playlist, &[999])
                .await
                .is_err()
        );
        assert_eq!(
            super::subtitle_segment_body(&bodies, None, Ts),
            "WEBVTT\n\n"
        );
        // An aligned slot still names its anchor, with no cues.
        let aligned = super::subtitle_segment_body(&bodies, Some(900_000), Ts);
        assert!(
            aligned.contains("X-TIMESTAMP-MAP=MPEGTS:900000"),
            "{aligned}"
        );
        assert!(!aligned.contains("-->"), "{aligned}");
        assert!(aligned.starts_with("WEBVTT\n"), "{aligned}");
    }

    /// Any other upstream failure (5xx, network) stays an error: the client
    /// retries instead of silently losing captions.
    #[tokio::test]
    async fn a_failed_segment_fetch_keeps_the_error_response() {
        let app = axum::Router::new().route(
            "/broken.vtt",
            axum::routing::get(|| async {
                (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "")
            }),
        );
        let (source, playlist_url) = subtitle_source(app).await;
        let store = remux_utils::Store::new(64);
        let playlist = (subtitle_playlist(&[(7, "broken.vtt")]), playlist_url);
        assert!(
            super::subtitle_segment_bodies(&store, &source, &playlist, &[7])
                .await
                .is_err()
        );
    }

    /// One fragment gone upstream, the next present: the slot keeps the
    /// present body's cues instead of failing.
    #[tokio::test]
    async fn a_partial_slot_keeps_the_bodies_that_arrived() {
        let present = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00:01.000 --> 00:00:02.000\nhello\n";
        let app = axum::Router::new()
            .route(
                "/gone.vtt",
                axum::routing::get(|| async {
                    (axum::http::StatusCode::NOT_FOUND, "")
                }),
            )
            .route(
                "/present.vtt",
                axum::routing::get(move || async move { present }),
            );
        let (source, playlist_url) = subtitle_source(app).await;
        let store = remux_utils::Store::new(64);
        let playlist = (
            subtitle_playlist(&[(392, "gone.vtt"), (393, "present.vtt")]),
            playlist_url,
        );
        let bodies =
            super::subtitle_segment_bodies(&store, &source, &playlist, &[392, 393])
                .await
                .unwrap();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        let body = super::subtitle_segment_body(&bodies, Some(900_000), Ts);
        assert!(body.contains("hello"), "{body}");
        assert!(body.contains("X-TIMESTAMP-MAP=MPEGTS:900000"), "{body}");
    }
}
