use crate::ids::UserId;
use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_anyhow::ApiResult as Result;
use axum_extra::extract::Query;
use chrono::Utc;
use http::StatusCode;
use remux_macros::{delete, get, post, query};
use serde_with::{DurationSeconds, serde_as};
use std::time::Duration;
use tracing::info;
use uuid::Uuid;

use crate::{
    AppState, IntoApiError, OptionExt, ResultExt, api,
    common::{TickUnit, ToRunTimeTicks},
    db,
    db::auth,
    playback::codec::CodecTarget,
    playback_session,
    playback_session::{ServedPlayback, TRANSCODE_CREATE_LOCKS},
    services::MediaResolveService,
    signals::{
        Event, PlaybackContext, PlaybackPosition, RemoteCommandInfo, RemotePlayInfo,
        RemotePlaystateInfo,
    },
};

/// Persist capabilities and keep DeviceProfile in its dedicated column. Empty
/// profiles are ignored so a client that sends `{}` during startup cannot
/// erase a useful profile already learned from PlaybackInfo.
async fn save_session_capabilities(
    db: &sqlx::SqlitePool,
    user_id: Uuid,
    device_id: &str,
    caps: &api::ClientCapabilitiesDto,
) {
    let mut stored_caps = caps.clone();
    stored_caps.device_profile = None;
    let _ = auth::Device::save_capabilities(db, user_id, device_id, &stored_caps).await;

    if let Some(profile) = caps
        .device_profile
        .as_ref()
        .filter(|profile| device_profile_has_content(profile))
    {
        let _ =
            auth::Device::save_device_profile(db, user_id, device_id, profile).await;
    }
}

fn device_profile_has_content(profile: &remux_sdks::remux::DeviceProfile) -> bool {
    profile
        .name
        .as_deref()
        .is_some_and(|name| {
            !name
                .trim()
                .is_empty()
        })
        || profile
            .max_streaming_bitrate
            .is_some()
        || profile
            .max_static_bitrate
            .is_some()
        || profile
            .music_streaming_transcoding_bitrate
            .is_some()
        || profile
            .max_static_music_bitrate
            .is_some()
        || !profile
            .direct_play_profiles
            .is_empty()
        || !profile
            .transcoding_profiles
            .is_empty()
        || !profile
            .container_profiles
            .is_empty()
        || !profile
            .codec_profiles
            .is_empty()
        || !profile
            .subtitle_profiles
            .is_empty()
}

#[post("/sessions/logout")]
pub async fn sessions_logout(
    State(state): State<AppState>,
    session: auth::AuthSession,
) -> Result<StatusCode> {
    auth::Device::delete_by_access_token(
        &state
            .ctx
            .db,
        session
            .device
            .access_token
            .expose(),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[post("/sessions/capabilities")]
pub async fn sessions_capabilities(
    State(state): State<AppState>,
    session: auth::AuthSession,
    body: Option<Json<api::ClientCapabilitiesDto>>,
) -> Result<StatusCode> {
    if let Some(Json(caps)) = body {
        save_session_capabilities(
            &state
                .ctx
                .db,
            session
                .user
                .id,
            &session
                .device
                .id,
            &caps,
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[post("/sessions/{id}/capabilities")]
pub async fn sessions_capabilities_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    session: auth::AuthSession,
    body: Option<Json<api::ClientCapabilitiesDto>>,
) -> Result<StatusCode> {
    if let Some(Json(caps)) = body {
        // The path selects the target device; the authenticated user's id
        // scopes the write, matching save_capabilities and preventing a
        // shared device id from updating another user's row.
        save_session_capabilities(
            &state
                .ctx
                .db,
            session
                .user
                .id,
            &id,
            &caps,
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[post("/sessions/playing")]
pub async fn report_playback_start(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Json(mut data): Json<api::PlaybackInfo>,
) -> Result<impl IntoResponse> {
    report_source_id(&state, &mut data).await;
    if !data
        .item_id
        .is_nil()
    {
        data.item_id = MediaResolveService::playable_item_id(
            &state.ctx,
            UserId(
                session
                    .user
                    .id,
            ),
            data.item_id,
        )
        .await;
    }
    state
        .ctx
        .sessions
        .start(
            &state
                .ctx
                .db,
            &session,
            &data,
        )
        .await
        .map_err(|e| {
            // Re-raise stream-limit errors as 403 Forbidden; everything else as 500.
            if e.to_string()
                .contains("Stream limit reached")
            {
                e.context_forbidden("Maximum concurrent streams reached")
            } else {
                e.context_internal("failed to start session")
            }
        })?;
    state
        .ctx
        .signals
        .emit(Event::SessionsChanged);
    let playback = state
        .ctx
        .sessions
        .get_by_device(
            &session
                .device
                .id,
        );
    state
        .ctx
        .signals
        .emit(Event::PlaybackStarted(PlaybackContext {
            user_id: session
                .user
                .id,
            media_id: data.item_id,
            position_ticks: data
                .position_ticks
                .unwrap_or(0),
            ..PlaybackContext::from_parts(&session, &data, playback.as_ref(), None)
        }));
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A report naming a picked group's version id as its source names the plain
/// group, the way the session and stream selection know it (see `VersionId`).
async fn report_source_id(state: &AppState, data: &mut api::PlaybackInfo) {
    let Some(source) = data
        .media_source_id
        .as_deref()
        .and_then(|sid| Uuid::parse_str(sid).ok())
    else {
        return;
    };
    if db::Media::get_by_id(
        &state
            .ctx
            .db,
        &source,
    )
    .await
    .ok()
    .flatten()
    .is_none()
    {
        if let Some(version) = crate::services::VersionId::decode(
            &state
                .ctx
                .db,
            source,
        )
        .await
        {
            data.media_source_id = Some(
                version
                    .group
                    .simple()
                    .to_string(),
            );
        }
    }
}

/// The item a progress/stop report is about. A version id maps back to its
/// owner. A stream's owner is its parent, but a stream group's owner is only the
/// last item it was browsed under (`StreamService::get_group_item`), which
/// another title sharing the group can overwrite mid-playback. For a group, the
/// live session playing that group knows what it started, so it wins. Only a
/// session playing that same group counts: Android TV's external player sends
/// a bare stop without a PlaySessionId, and the device's latest session may be
/// another title.
async fn report_item_id(
    state: &AppState,
    session: &auth::AuthSession,
    data: &api::PlaybackInfo,
) -> Uuid {
    let is_group = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &data.item_id,
    )
    .await
    .ok()
    .flatten()
    .is_some_and(|m| m.kind == db::MediaKind::StreamGroup);
    if is_group {
        let live = data
            .play_session_id
            .as_deref()
            .and_then(|psid| {
                state
                    .ctx
                    .sessions
                    .get(psid)
            })
            .or_else(|| {
                state
                    .ctx
                    .sessions
                    .get_by_device(
                        &session
                            .device
                            .id,
                    )
            })
            .filter(|s| {
                s.media_source_id
                    .as_deref()
                    .and_then(|sid| Uuid::parse_str(sid).ok())
                    == Some(data.item_id)
            });
        if let Some(live) = live {
            return live.item_id;
        }
    }
    MediaResolveService::playable_item_id(
        &state.ctx,
        UserId(
            session
                .user
                .id,
        ),
        data.item_id,
    )
    .await
}

#[post("/sessions/playing/progress")]
pub async fn report_playback_progress(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Json(mut data): Json<api::PlaybackInfo>,
) -> Result<impl IntoResponse> {
    report_source_id(&state, &mut data).await;
    if !data
        .item_id
        .is_nil()
    {
        data.item_id = report_item_id(&state, &session, &data).await;
    }
    // Jellyfin clients report progress every few seconds whether playing or
    // paused, so only a change of pause state is an event; the state is read
    // before the session is updated.
    let was_paused = state
        .ctx
        .sessions
        .get_by_device(
            &session
                .device
                .id,
        )
        .is_some_and(|s| s.is_paused);
    state
        .ctx
        .sessions
        .start_if_unknown(
            &state
                .ctx
                .db,
            &session,
            &data,
        )
        .await;
    let effective_psid = data
        .play_session_id
        .clone()
        .or_else(|| {
            state
                .ctx
                .sessions
                .get_by_device(
                    &session
                        .device
                        .id,
                )
                .map(|s| s.play_session_id)
        });
    if let Some(ref psid) = effective_psid {
        let before = state
            .ctx
            .sessions
            .get(psid);
        let item_id = Some(data.item_id)
            .filter(|id| !id.is_nil())
            .or_else(|| {
                before
                    .as_ref()
                    .map(|b| b.item_id)
            });
        let release = item_id.and_then(|item_id| {
            crate::services::StreamService::played_release(
                &state.ctx,
                psid,
                item_id,
                data.media_source_id
                    .as_deref()
                    .or(before
                        .as_ref()
                        .and_then(|b| {
                            b.media_source_id
                                .as_deref()
                        })),
            )
        });
        state
            .ctx
            .sessions
            .progress(
                &state
                    .ctx
                    .db,
                &session.user,
                psid,
                &data,
                release,
            )
            .await
            .context_internal("failed to update progress")?;
        // Near the end of an episode the next one is warmed, for autoplay.
        if let (Some(item_id), Some(position_ticks)) = (item_id, data.position_ticks) {
            super::playback::warm_next_episode(
                state
                    .ctx
                    .clone(),
                session
                    .user
                    .clone(),
                session
                    .device
                    .clone(),
                item_id,
                position_ticks,
            );
        }
        if let Some(before) = before.as_ref() {
            crate::services::StreamService::remember_track_choice(
                &state.ctx,
                &session.user,
                before,
                &data,
            )
            .await;
        }
        state
            .ctx
            .signals
            .emit(Event::SessionsChanged);
        let playback = state
            .ctx
            .sessions
            .get(psid);
        if let Some(current_playback) = playback.as_ref()
            && session
                .device
                .is_4k_capable
                .is_none()
        {
            state
                .ctx
                .signals
                .emit(Event::PlaybackPosition(PlaybackPosition {
                    context: PlaybackContext {
                        user_id: session
                            .user
                            .id,
                        media_id: current_playback.item_id,
                        position_ticks: data
                            .position_ticks
                            .unwrap_or(current_playback.position_ticks),
                        is_paused: data.is_paused,
                        ..PlaybackContext::from_parts(
                            &session,
                            &data,
                            Some(current_playback),
                            Some(psid),
                        )
                    },
                    reported_at: std::time::Instant::now(),
                    video_is_copied: current_playback.video_is_copied(),
                }));
        }
        // A pause, or a resume of a paused session: plain progress reports
        // emit nothing.
        if data.is_paused != was_paused {
            state
                .ctx
                .signals
                .emit(Event::PlaybackProgress(PlaybackContext {
                    user_id: session
                        .user
                        .id,
                    media_id: data.item_id,
                    position_ticks: data
                        .position_ticks
                        .unwrap_or(0),
                    is_paused: data.is_paused,
                    ..PlaybackContext::from_parts(
                        &session,
                        &data,
                        playback.as_ref(),
                        Some(psid),
                    )
                }));
        }
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[post("/sessions/playing/stopped")]
pub async fn report_playback_stopped(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Json(mut data): Json<api::PlaybackInfo>,
) -> Result<impl IntoResponse> {
    report_source_id(&state, &mut data).await;
    if !data
        .item_id
        .is_nil()
    {
        data.item_id = report_item_id(&state, &session, &data).await;
    }
    let effective_psid = data
        .play_session_id
        .clone()
        .or_else(|| {
            state
                .ctx
                .sessions
                .get_by_device(
                    &session
                        .device
                        .id,
                )
                .map(|s| s.play_session_id)
        });
    if let Some(ref psid) = effective_psid {
        // Read before `stopped` clears the session, and the only id a client
        // is guaranteed to have given us: a stop report may carry none.
        let playback = state
            .ctx
            .sessions
            .get(psid);
        let changed_item_id = (!data
            .item_id
            .is_nil())
        .then_some(data.item_id)
        .or_else(|| {
            playback
                .as_ref()
                .map(|playback| playback.item_id)
                .filter(|item_id| !item_id.is_nil())
        });
        let position_ticks = if let Some(position_ticks) = data.position_ticks {
            position_ticks
        } else if let Some(position_ticks) = playback
            .as_ref()
            .map(|p| p.position_ticks)
        {
            position_ticks
        } else {
            match changed_item_id {
                Some(item_id) => {
                    playback_session::PlaybackSessionManager::persisted_position_ticks(
                        &state
                            .ctx
                            .db,
                        &session.user,
                        item_id,
                    )
                    .await
                    .unwrap_or(0)
                }
                None => 0,
            }
        };
        let release = changed_item_id.and_then(|item_id| {
            crate::services::StreamService::played_release(
                &state.ctx,
                psid,
                item_id,
                data.media_source_id
                    .as_deref()
                    .or(playback
                        .as_ref()
                        .and_then(|p| {
                            p.media_source_id
                                .as_deref()
                        })),
            )
            .filter(|id| *id != item_id)
            .or_else(|| {
                state
                    .ctx
                    .store
                    .get::<uuid::Uuid>(crate::store_keys::device_stream(
                        item_id,
                        &session
                            .device
                            .id,
                    ))
                    .map(|id| *id)
            })
        });
        let pctx =
            PlaybackContext::from_parts(&session, &data, playback.as_ref(), Some(psid));
        // Whether this counted as a watch is decided by the threshold check
        // inside `stopped`, so its answer is carried out rather than inferred
        // from `played_at`, which stays set from every earlier watch.
        let played = state
            .ctx
            .sessions
            .stopped(&state.ctx, &session.user, psid, &data, release)
            .await
            .context_internal("failed to record stop")?;
        state
            .ctx
            .signals
            .emit(Event::SessionsChanged);
        if let Some(item_id) = changed_item_id {
            if data
                .play_session_id
                .is_none()
            {
                state
                    .ctx
                    .sessions
                    .stop_unreported(
                        &session
                            .device
                            .id,
                        session
                            .user
                            .id,
                        item_id,
                    )
                    .await;
            }
            state
                .ctx
                .signals
                .emit(Event::PlaybackStopped(PlaybackContext {
                    user_id: session
                        .user
                        .id,
                    media_id: item_id,
                    position_ticks,
                    played,
                    ..pctx
                }));
        }
    } else if !data
        .item_id
        .is_nil()
    {
        state
            .ctx
            .sessions
            .stop_unreported(
                &session
                    .device
                    .id,
                session
                    .user
                    .id,
                data.item_id,
            )
            .await;
        // No play session to attach this stop to: the client never reported a
        // start and sent no `PlaySessionId`. The stop
        // still names the item and the position, and Jellyfin persists it
        // regardless of session state, so record it the same way.
        let position_ticks = data
            .position_ticks
            .unwrap_or(0);
        let release = data
            .media_source_id
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .filter(|id| *id != data.item_id)
            .or_else(|| {
                state
                    .ctx
                    .store
                    .get::<uuid::Uuid>(crate::store_keys::device_stream(
                        data.item_id,
                        &session
                            .device
                            .id,
                    ))
                    .map(|id| *id)
            });
        let played = playback_session::PlaybackSessionManager::persist_stop(
            &state.ctx,
            &session.user,
            Some(data.item_id),
            data.position_ticks,
            release,
        )
        .await
        .context_internal("failed to record stop")?;
        state
            .ctx
            .signals
            .emit(Event::PlaybackStopped(PlaybackContext {
                user_id: session
                    .user
                    .id,
                media_id: data.item_id,
                position_ticks,
                played,
                ..PlaybackContext::from_parts(&session, &data, None, None)
            }));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[query]
pub struct PingQuery {
    pub play_session_id: String,
}

#[post("/sessions/playing/ping")]
pub async fn ping_playback_session(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<PingQuery>,
) -> Result<impl IntoResponse> {
    state
        .ctx
        .sessions
        .ping(&q.play_session_id);
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[post("/sessions/capabilities/full")]
pub async fn sessions_capabilities_full(
    State(state): State<AppState>,
    session: auth::AuthSession,
    body: Option<Json<api::ClientCapabilitiesDto>>,
) -> Result<StatusCode> {
    if let Some(Json(caps)) = body {
        save_session_capabilities(
            &state
                .ctx
                .db,
            session
                .user
                .id,
            &session
                .device
                .id,
            &caps,
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[post("/sessions/{id}/capabilities/full")]
pub async fn sessions_capabilities_full_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    session: auth::AuthSession,
    body: Option<Json<api::ClientCapabilitiesDto>>,
) -> Result<StatusCode> {
    if let Some(Json(caps)) = body {
        save_session_capabilities(
            &state
                .ctx
                .db,
            session
                .user
                .id,
            &id,
            &caps,
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[serde_as]
#[query]
#[derive(Default)]
pub struct SessionsQuery {
    #[serde(rename = "activeWithinSeconds", alias = "ActiveWithinSeconds")]
    #[serde_as(as = "Option<DurationSeconds<u64>>")]
    #[schemars(with = "Option<u64>")]
    active_within: Option<Duration>,
    device_id: Option<String>,
    controllable_by_user_id: Option<Uuid>,
}

/// Build the full session list — shared by the HTTP handler and the WS push.
pub(crate) async fn build_session_list(
    state: &AppState,
    active_within: Option<Duration>,
    device_id: Option<&str>,
) -> anyhow::Result<Vec<api::SessionInfoDto>> {
    let mut devices = auth::Device::get_all(
        &state
            .ctx
            .db,
        active_within,
    )
    .await?;
    if let Some(did) = device_id {
        devices.retain(|d| d.id == did);
    }
    let playback_sessions = state
        .ctx
        .sessions
        .get_all();

    let mut sessions = Vec::with_capacity(devices.len());
    for device in devices {
        // Prefer a session that has an active transcode attached; fall back to
        // any session for this device. This handles quality-switch windows where
        // a new stub coexists with the old session that had its transcode
        // cleared. Like Jellyfin, a stub shows nothing before a report.
        let ps = playback_sessions
            .iter()
            .filter(|s| s.device_id == device.id && s.is_reported())
            .max_by_key(|s| {
                (
                    s.transcode
                        .is_some(),
                    s.last_activity,
                )
            });

        // Load full media from DB if there's an active playback session.
        // Use get_by_filter so preload_parents runs and db_media_to_item can
        // populate series_name / season_name for episodes.
        let mut media = if let Some(ps) = ps {
            db::Media::get_by_filter(
                &state
                    .ctx
                    .db,
                &db::MediaFilter {
                    id: Some(vec![ps.item_id]),
                    ..Default::default()
                },
            )
            .await
            .ok()
            .map(|r| {
                r.records
                    .into_iter()
                    .next()
            })
            .flatten()
        } else {
            None
        };

        // Load the source being played: the release PlaybackInfo selected,
        // else the reported media_source_id. The reported id alone can be the
        // item's own, as auto-play answers stamp it on the first source.
        // The source has probe_data with MediaStreams from ffprobe.
        let mut source_media = match ps.and_then(|p| {
            crate::services::StreamService::played_release(
                &state.ctx,
                &p.play_session_id,
                p.item_id,
                p.media_source_id
                    .as_deref(),
            )
        }) {
            Some(source_id) => db::Media::get_by_id(
                &state
                    .ctx
                    .db,
                &source_id,
            )
            .await
            .ok()
            .flatten(),
            None => None,
        };

        // Fallback: if media_source_id didn't yield probe data, try the first
        // Source child of the item (covers cases where media_source_id is missing
        // or points to the parent item itself without probe data).
        if source_media
            .as_ref()
            .and_then(|m| {
                m.probe_data
                    .as_ref()
            })
            .is_none()
        {
            if let Some(m) = media.as_mut() {
                if let Ok(sources) = m
                    .streams(
                        &state
                            .ctx
                            .db,
                    )
                    .await
                {
                    if let Some(s) = sources
                        .into_iter()
                        .find(|s| {
                            s.probe_data
                                .is_some()
                        })
                    {
                        source_media = Some(s);
                    }
                }
            }
        }

        // The played source stands in for the stub sources, so the
        // now-playing item's source is the version being played.
        if let (Some(m), Some(source)) = (media.as_mut(), source_media.as_ref()) {
            if m.sources
                .is_none()
                && source.parent_id == Some(m.id)
            {
                m.sources = Some(vec![source.clone()]);
            }
        }

        let probe_data = source_media
            .as_ref()
            .and_then(|m| {
                m.probe_data
                    .as_ref()
            })
            .or_else(|| {
                media
                    .as_ref()
                    .and_then(|m| {
                        m.probe_data
                            .as_ref()
                    })
            });

        // Populate now-playing item from DB for full metadata.
        let now_playing = if let Some(ps) = ps {
            let mut item = media
                .as_ref()
                .map(|m| {
                    api::db_media_to_item(m.clone(), false, &db::Translations::none())
                })
                .unwrap_or_else(|| api::BaseItemDto {
                    id: ps.item_id,
                    ..Default::default()
                });
            // Attach MediaStreams from probe data so clients can see track info.
            if let Some(probe) = probe_data {
                if !probe
                    .media_streams
                    .is_empty()
                {
                    if item
                        .media_streams
                        .is_none()
                    {
                        item.media_streams = Some(
                            probe
                                .media_streams
                                .clone(),
                        );
                    }
                    // Populate MediaStreams inside each MediaSource so clients
                    // that read streams from the source (e.g. Streamyfin) get
                    // the full track list even in the Sessions response.
                    if let Some(ref mut sources) = item.media_sources {
                        for source in sources.iter_mut() {
                            if source
                                .media_streams
                                .is_empty()
                            {
                                source.media_streams = probe
                                    .media_streams
                                    .clone();
                            }
                        }
                    }
                }
            }
            Some(item)
        } else {
            None
        };

        // Attach TranscodingInfo with enriched metadata from probe data.
        let transcode_guard = if let Some(ts) = ps.and_then(|ps| {
            ps.transcode
                .clone()
        }) {
            Some(
                ts.read_owned()
                    .await,
            )
        } else {
            None
        };
        let transcoding_info = transcode_guard
            .as_deref()
            .map(|ts| {
                // Pull width/height/bitrate/channels from source media probe data.
                let video_stream = probe_data.and_then(|p| {
                    p.media_streams
                        .iter()
                        .find(|s| s.type_ == api::MediaStreamType::Video)
                });
                let width = video_stream.and_then(|v| {
                    v.width
                        .map(|x| x as i32)
                });
                let height = video_stream.and_then(|v| {
                    v.height
                        .map(|x| x as i32)
                });
                let audio_channels = probe_data.and_then(|p| {
                    p.media_streams
                        .iter()
                        .find(|s| s.type_ == api::MediaStreamType::Audio)
                        .and_then(|a| {
                            a.channels
                                .map(|x| x as i32)
                        })
                });

                // Compute completion percentage from transcode progress.
                let completion_percentage = if ts.runtime_ticks > 0 {
                    let start_ticks = (ts.start_time_secs as i64)
                        .to_ticks(TickUnit::Seconds)
                        .unwrap_or(0);
                    let last_seg = ts
                        .last_segment_index
                        .load(std::sync::atomic::Ordering::Relaxed)
                        as i64;
                    let transcoded_ticks = start_ticks
                        + ((last_seg + 1) * ts.segment_length as i64)
                            .to_ticks(TickUnit::Seconds)
                            .unwrap_or(0);
                    Some(
                        (transcoded_ticks as f64 / ts.runtime_ticks as f64 * 100.0)
                            .min(100.0),
                    )
                } else {
                    None
                };

                // Use the actual source codec name when ffmpeg is copying the
                // stream (remux). Clients use VideoCodec/AudioCodec to display
                // the stream format, so "copy" is meaningless to them.
                let video_codec_name = match &ts.video_codec {
                    CodecTarget::Copy => ts
                        .source_video_codec
                        .clone()
                        .unwrap_or_else(|| "copy".to_string()),
                    CodecTarget::Transcode(codec) => codec.clone(),
                };
                let audio_codec_name = match &ts.audio_codec {
                    CodecTarget::Copy => ts
                        .source_audio_codec
                        .clone()
                        .unwrap_or_else(|| "copy".to_string()),
                    CodecTarget::Transcode(codec) => codec.clone(),
                };

                let is_video_direct = ts
                    .video_codec
                    .is_copy();
                let container = if ts.use_fmp4() { "fmp4" } else { "ts" };
                let bitrate = if is_video_direct {
                    probe_data.and_then(|p| p.bitrate)
                } else {
                    ts.video_bitrate
                        .map(|b| b as i64)
                };
                api::TranscodingInfo {
                    audio_codec: Some(audio_codec_name),
                    video_codec: Some(video_codec_name),
                    container: Some(container.to_string()),
                    is_video_direct,
                    is_audio_direct: ts
                        .audio_codec
                        .is_copy(),
                    bitrate,
                    framerate: ts.source_frame_rate,
                    width,
                    height,
                    audio_channels,
                    completion_percentage,
                    hardware_acceleration_type: ts
                        .hardware_acceleration_type
                        .clone(),
                    transcode_reasons: ts
                        .transcode_reasons
                        .clone(),
                    ..Default::default()
                }
            })
            // Progressive FFmpeg streams have no HLS job. Clients label them
            // Remux / Direct Stream from the direct flags, and read a missing
            // VideoCodec as audio-only output — so a re-encoded video must be
            // named, or it would show as a remux.
            .or_else(|| match ps.and_then(|ps| ps.served()) {
                Some(ServedPlayback::Ffmpeg {
                    video,
                    audio,
                    progress,
                }) => {
                    let video_stream = probe_data.and_then(|p| {
                        p.media_streams
                            .iter()
                            .find(|s| s.type_ == api::MediaStreamType::Video)
                    });
                    let probe_width = video_stream.and_then(|v| {
                        v.width
                            .map(|x| x as i32)
                    });
                    let probe_height = video_stream.and_then(|v| {
                        v.height
                            .map(|x| x as i32)
                    });
                    let probe_audio_channels = probe_data.and_then(|p| {
                        p.media_streams
                            .iter()
                            .find(|s| s.type_ == api::MediaStreamType::Audio)
                            .and_then(|a| {
                                a.channels
                                    .map(|x| x as i32)
                            })
                    });
                    let prog = progress.as_deref();
                    Some(api::TranscodingInfo {
                        video_codec: video
                            .codec
                            .clone(),
                        audio_codec: audio
                            .codec
                            .clone(),
                        container: prog.map(|p| {
                            p.container
                                .clone()
                        }),
                        is_video_direct: video.copied,
                        is_audio_direct: audio.copied,
                        bitrate: prog.and_then(|p| p.bitrate),
                        framerate: prog.and_then(|p| p.framerate()),
                        completion_percentage: prog
                            .and_then(|p| p.completion_percentage()),
                        width: prog
                            .and_then(|p| p.width)
                            .or_else(|| {
                                video
                                    .copied
                                    .then_some(probe_width)
                                    .flatten()
                            }),
                        height: prog
                            .and_then(|p| p.height)
                            .or_else(|| {
                                video
                                    .copied
                                    .then_some(probe_height)
                                    .flatten()
                            }),
                        audio_channels: prog
                            .and_then(|p| p.audio_channels)
                            .or(probe_audio_channels),
                        hardware_acceleration_type: prog.and_then(|p| {
                            p.hardware_acceleration_type
                                .clone()
                        }),
                        ..Default::default()
                    })
                }
                _ => None,
            });

        // Build PlayState from active playback session, always non-null.
        let play_state = Some(
            ps.map(|ps| api::PlayerStateInfo {
                position_ticks: Some(ps.position_ticks),
                can_seek: ps.can_seek,
                is_paused: ps.is_paused,
                is_muted: ps.is_muted,
                volume_level: ps.volume_level,
                audio_stream_index: ps.audio_stream_index,
                subtitle_stream_index: ps.subtitle_stream_index,
                media_source_id: ps
                    .media_source_id
                    .clone(),
                play_method: ps
                    .play_method
                    .clone(),
                repeat_mode: "RepeatNone".to_string(),
                playback_order: "Default".to_string(),
            })
            .unwrap_or_default(),
        );

        let capabilities = Some(
            device
                .parsed_capabilities()
                .unwrap_or_default(),
        );

        let (
            playable_media_types,
            supported_commands,
            supports_media_control,
            supports_remote_control,
        ) = capabilities
            .as_ref()
            .map_or((vec![], vec![], false, false), |c| {
                (
                    c.playable_media_types
                        .clone(),
                    c.supported_commands
                        .clone(),
                    c.supports_media_control,
                    c.supports_media_control,
                )
            });

        let last_paused_date = ps.and_then(|ps| ps.last_paused_at);
        let now_playing_queue: Vec<_> = ps
            .and_then(|ps| {
                ps.now_playing_queue
                    .clone()
            })
            .unwrap_or_default();
        let playlist_item_id = ps.and_then(|ps| {
            ps.playlist_item_id
                .clone()
        });

        // Populate NowPlayingQueueFullItems from queue item IDs.
        let mut now_playing_queue_full_items =
            Vec::with_capacity(now_playing_queue.len());
        for qi in &now_playing_queue {
            if let Ok(Some(m)) = db::Media::get_by_id(
                &state
                    .ctx
                    .db,
                &qi.id,
            )
            .await
            {
                now_playing_queue_full_items.push(api::db_media_to_item(
                    m,
                    false,
                    &db::Translations::none(),
                ));
            }
        }

        let remote_end_point = device
            .remote_ip
            .clone();

        let user_name = device
            .user(
                &state
                    .ctx
                    .db,
            )
            .await?
            .map(|u| u.username)
            .unwrap_or_default();

        sessions.push(api::SessionInfoDto {
            id: Some(
                device
                    .id
                    .clone(),
            ),
            device_id: Some(
                device
                    .id
                    .clone(),
            ),
            device_name: Some(
                device
                    .name
                    .clone(),
            ),
            client: Some(
                device
                    .app_name
                    .clone(),
            ),
            application_version: Some(
                device
                    .app_version
                    .clone(),
            ),
            user_id: device.user_id,
            user_name: Some(user_name),
            last_activity_date: device
                .last_activity_at
                .unwrap_or_else(Utc::now),
            last_playback_check_in: device
                .last_activity_at
                .unwrap_or_else(Utc::now),
            last_paused_date,
            remote_end_point,
            now_playing_item: now_playing,
            now_playing_queue,
            now_playing_queue_full_items,
            playlist_item_id,
            transcoding_info,
            play_state,
            capabilities,
            playable_media_types,
            supported_commands,
            supports_media_control,
            supports_remote_control,
            is_active: true,
            server_id: crate::common::server_id(),
            ..Default::default()
        });
    }

    Ok(sessions)
}

/// Get all active sessions
#[get("/sessions", response = Vec<crate::api::SessionInfoDto>)]
pub async fn get_sessions(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<SessionsQuery>,
) -> Result<impl IntoResponse> {
    // Unlike Jellyfin (in-memory sessions that vanish on restart), our sessions
    // accumulate in the DB forever. Without a default window, GET /Sessions
    // returns every device that ever connected. Clients send KeepAlive every
    // ~30 s, so 2 min gives comfortable headroom while keeping the list clean.
    let active_within = q
        .active_within
        .or(Some(Duration::from_secs(120)));
    let mut sessions = build_session_list(
        &state,
        active_within,
        q.device_id
            .as_deref(),
    )
    .await?;

    if let Some(ctrl_uid) = q.controllable_by_user_id {
        // Only remotely-controllable sessions (require active WS / media control capability).
        sessions.retain(|s| s.supports_remote_control);

        let ctrl_user = db::User::get_by_id(
            &state
                .ctx
                .db,
            &ctrl_uid,
        )
        .await?;
        let can_control_others = ctrl_user
            .as_ref()
            .map_or(false, |u| u.can_remote_control_others());
        if !can_control_others {
            sessions.retain(|s| s.user_id == ctrl_uid);
        }
    }

    Ok(Json(sessions))
}

#[post("/userplayeditems/{id}")]
pub async fn user_mark_played(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    api::users::set_played(&state, &user, id, true).await
}

#[delete("/userplayeditems/{id}")]
pub async fn user_unmark_played(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    api::users::set_played(&state, &user, id, false).await
}

/// Jellyfin-compatible master HLS playlist endpoint.
/// Creates a transcode session and returns a master.m3u8 playlist.

#[query]
#[derive(Default)]
pub struct RemotePlayQuery {
    item_ids: remux_sdks::CommaSeparatedList<Uuid>,
    play_command: Option<String>,
    start_position_ticks: Option<i64>,
    media_source_id: Option<String>,
    audio_stream_index: Option<i32>,
    subtitle_stream_index: Option<i32>,
    start_index: Option<i32>,
}

#[query]
#[derive(Default)]
pub struct RemotePlaystateQuery {
    seek_position_ticks: Option<i64>,
    controlling_user_id: Option<String>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum_macros::Display, strum_macros::EnumString,
)]
#[strum(serialize_all = "PascalCase", ascii_case_insensitive)]
enum PlaystateCommand {
    Stop,
    Pause,
    Unpause,
    NextTrack,
    PreviousTrack,
    Seek,
    Rewind,
    FastForward,
    PlayPause,
}

#[query]
#[derive(Default)]
pub struct RemoteViewingQuery {
    item_type: Option<String>,
    item_id: Option<String>,
    item_name: Option<String>,
}

#[query]
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RemoteFullCommand {
    name: Option<String>,
    controlling_user_id: Option<String>,
    arguments: Option<std::collections::HashMap<String, String>>,
}

#[query]
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RemoteMessageBody {
    header: Option<String>,
    text: Option<String>,
    timeout_ms: Option<i64>,
}

/// Instruct a session to play a list of items.
#[post("/sessions/{sessionid}/playing")]
pub async fn remote_play(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(session_id): Path<String>,
    Query(q): Query<RemotePlayQuery>,
) -> Result<impl IntoResponse> {
    let device = auth::Device::get_by_id(
        &state
            .ctx
            .db,
        &session_id,
    )
    .await?
    .context_not_found("session not found")?;
    if device.user_id
        != session
            .user
            .id
        && !session
            .user
            .can_remote_control_others()
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("cannot control other users' sessions"));
    }
    let data = serde_json::json!({
        "ItemIds": *q.item_ids,
        "PlayCommand": q.play_command.unwrap_or_else(|| "PlayNow".to_string()),
        "StartPositionTicks": q.start_position_ticks.unwrap_or(0),
        "MediaSourceId": q.media_source_id,
        "AudioStreamIndex": q.audio_stream_index,
        "SubtitleStreamIndex": q.subtitle_stream_index,
        "StartIndex": q.start_index,
    });
    let receivers = state
        .ctx
        .ws_tx
        .receiver_count();
    info!(device_id = %device.id, ws_receivers = receivers, "sending remote Play command");
    state
        .ctx
        .signals
        .emit(Event::RemotePlay(RemotePlayInfo {
            device_id: device
                .id
                .clone(),
            data,
        }));
    Ok(StatusCode::NO_CONTENT)
}

/// Send a playstate command (pause/stop/seek/next/prev) to a session.
#[post("/sessions/{sessionid}/playing/{command}")]
pub async fn remote_playstate_command(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((session_id, command)): Path<(String, String)>,
    Query(q): Query<RemotePlaystateQuery>,
) -> Result<impl IntoResponse> {
    let device = auth::Device::get_by_id(
        &state
            .ctx
            .db,
        &session_id,
    )
    .await?
    .context_not_found("session not found")?;
    if device.user_id
        != session
            .user
            .id
        && !session
            .user
            .can_remote_control_others()
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("cannot control other users' sessions"));
    }
    let command = command
        .parse::<PlaystateCommand>()
        .context_bad_request("invalid playstate command")?;
    let data = serde_json::json!({
        "Command": command.to_string(),
        "SeekPositionTicks": q.seek_position_ticks,
        "ControllingUserId": q.controlling_user_id,
    });
    state
        .ctx
        .signals
        .emit(Event::RemotePlaystate(RemotePlaystateInfo {
            device_id: device.id,
            data,
        }));
    Ok(StatusCode::NO_CONTENT)
}

/// Send a named general command (e.g. VolumeUp) to a session.
#[post("/sessions/{sessionid}/command/{command}")]
pub async fn remote_general_command(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((session_id, command)): Path<(String, String)>,
) -> Result<impl IntoResponse> {
    let device = auth::Device::get_by_id(
        &state
            .ctx
            .db,
        &session_id,
    )
    .await?
    .context_not_found("session not found")?;
    if device.user_id
        != session
            .user
            .id
        && !session
            .user
            .can_remote_control_others()
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("cannot control other users' sessions"));
    }
    let data = serde_json::json!({ "Name": command, "Arguments": {} });
    state
        .ctx
        .signals
        .emit(Event::RemoteCommand(RemoteCommandInfo {
            device_id: device.id,
            data,
        }));
    Ok(StatusCode::NO_CONTENT)
}

/// Send a full general command object to a session.
#[post("/sessions/{sessionid}/command")]
pub async fn remote_full_command(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(session_id): Path<String>,
    Json(body): Json<RemoteFullCommand>,
) -> Result<impl IntoResponse> {
    let device = auth::Device::get_by_id(
        &state
            .ctx
            .db,
        &session_id,
    )
    .await?
    .context_not_found("session not found")?;
    if device.user_id
        != session
            .user
            .id
        && !session
            .user
            .can_remote_control_others()
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("cannot control other users' sessions"));
    }
    let data = serde_json::json!({
        "Name": body.name,
        "ControllingUserId": body.controlling_user_id,
        "Arguments": body.arguments.unwrap_or_default(),
    });
    state
        .ctx
        .signals
        .emit(Event::RemoteCommand(RemoteCommandInfo {
            device_id: device.id,
            data,
        }));
    Ok(StatusCode::NO_CONTENT)
}

/// Send a system command to a session (forwarded as a GeneralCommand).
#[post("/sessions/{sessionid}/system/{command}")]
pub async fn remote_system_command(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((session_id, command)): Path<(String, String)>,
) -> Result<impl IntoResponse> {
    let device = auth::Device::get_by_id(
        &state
            .ctx
            .db,
        &session_id,
    )
    .await?
    .context_not_found("session not found")?;
    if device.user_id
        != session
            .user
            .id
        && !session
            .user
            .can_remote_control_others()
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("cannot control other users' sessions"));
    }
    let data = serde_json::json!({ "Name": command, "Arguments": {} });
    state
        .ctx
        .signals
        .emit(Event::RemoteCommand(RemoteCommandInfo {
            device_id: device.id,
            data,
        }));
    Ok(StatusCode::NO_CONTENT)
}

/// Display a message on a session.
#[post("/sessions/{sessionid}/message")]
pub async fn remote_message(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(session_id): Path<String>,
    Json(body): Json<RemoteMessageBody>,
) -> Result<impl IntoResponse> {
    let device = auth::Device::get_by_id(
        &state
            .ctx
            .db,
        &session_id,
    )
    .await?
    .context_not_found("session not found")?;
    if device.user_id
        != session
            .user
            .id
        && !session
            .user
            .can_remote_control_others()
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("cannot control other users' sessions"));
    }
    let data = serde_json::json!({
        "Name": "DisplayMessage",
        "Arguments": {
            "Header": body.header.unwrap_or_default(),
            "Text": body.text.unwrap_or_default(),
            "TimeoutMs": body.timeout_ms,
        },
    });
    state
        .ctx
        .signals
        .emit(Event::RemoteCommand(RemoteCommandInfo {
            device_id: device.id,
            data,
        }));
    Ok(StatusCode::NO_CONTENT)
}

/// Instruct a session to browse to an item.
#[post("/sessions/{sessionid}/viewing")]
pub async fn remote_viewing(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(session_id): Path<String>,
    Query(q): Query<RemoteViewingQuery>,
) -> Result<impl IntoResponse> {
    let device = auth::Device::get_by_id(
        &state
            .ctx
            .db,
        &session_id,
    )
    .await?
    .context_not_found("session not found")?;
    if device.user_id
        != session
            .user
            .id
        && !session
            .user
            .can_remote_control_others()
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("cannot control other users' sessions"));
    }
    let data = serde_json::json!({
        "Name": "DisplayContent",
        "Arguments": {
            "ItemType": q.item_type.unwrap_or_default(),
            "ItemId": q.item_id.unwrap_or_default(),
            "ItemName": q.item_name.unwrap_or_default(),
        },
    });
    state
        .ctx
        .signals
        .emit(Event::RemoteCommand(RemoteCommandInfo {
            device_id: device.id,
            data,
        }));
    Ok(StatusCode::NO_CONTENT)
}

/// Report that this client is currently viewing an item.
#[post("/sessions/viewing")]
pub async fn report_viewing(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(StatusCode::NO_CONTENT)
}

/// Add an additional user to a session.
#[post("/sessions/{sessionid}/user/{userid}")]
pub async fn add_session_user(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
    Path((_session_id, _user_id)): Path<(String, Uuid)>,
) -> Result<impl IntoResponse> {
    Ok(StatusCode::NO_CONTENT)
}

#[delete("/sessions/{sessionid}/user/{userid}")]
pub async fn remove_session_user(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
    Path((_session_id, _user_id)): Path<(String, Uuid)>,
) -> Result<impl IntoResponse> {
    Ok(StatusCode::NO_CONTENT)
}

/// Stops and cleans up a transcoding session.
#[delete("/videos/activeencodings")]
pub async fn delete_transcoding(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    Query(q): Query<api::HlsVideoQuery>,
) -> Result<impl IntoResponse> {
    if let Some(play_session_id) = q.play_session_id {
        info!("Stopping transcode session: {}", play_session_id);
        // Wait out a transcode being created for this session, so the stop
        // finds it.
        let _create = TRANSCODE_CREATE_LOCKS
            .lock_if_exists(&play_session_id)
            .await;
        state
            .ctx
            .sessions
            .stop_transcode(&play_session_id)
            .await;
        state
            .ctx
            .signals
            .emit(Event::SessionsChanged);
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::PlaystateCommand;

    #[test]
    fn playstate_commands_keep_jellyfin_enum_casing() {
        for (request_path, protocol_value) in [
            ("stop", "Stop"),
            ("PAUSE", "Pause"),
            ("unpause", "Unpause"),
            ("nexttrack", "NextTrack"),
            ("previoustrack", "PreviousTrack"),
            ("seek", "Seek"),
            ("rewind", "Rewind"),
            ("fastforward", "FastForward"),
            ("playpause", "PlayPause"),
        ] {
            let command = request_path
                .parse::<PlaystateCommand>()
                .unwrap();
            assert_eq!(command.to_string(), protocol_value);
        }

        assert!(
            "invalid"
                .parse::<PlaystateCommand>()
                .is_err()
        );
    }
}

#[cfg(test)]
mod e2e_tests {
    use axum_test::TestServer;
    use http::{StatusCode, header::HeaderValue};
    use serde_json::json;
    use std::sync::Arc;
    use uuid::Uuid;

    use crate::{
        AppContext,
        addons::media_tracker::{
            MediaTrackerAddon, MediaTrackerCapabilities, MediaTrackerCredentials,
            MediaTrackerCtx, MediaTrackerEvent, MediaTrackerEventKind,
            MediaTrackerResult, MediaTrackerTarget,
        },
        db,
        integration_test::{
            AUTH_HEADER, auth_header_with_token, authenticated_server,
            insert_test_source, seed_movie,
        },
        playback::session::TranscodeSession,
    };

    async fn post_capabilities_full(
        server: &axum_test::TestServer,
        token: &str,
        body: serde_json::Value,
    ) {
        post_capabilities_full_to(server, token, "/sessions/capabilities/full", body)
            .await;
    }

    async fn post_capabilities_full_to(
        server: &axum_test::TestServer,
        token: &str,
        path: &str,
        body: serde_json::Value,
    ) {
        server
            .post(path)
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(token)).unwrap(),
            )
            .json(&body)
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }

    fn browser_profile(name: &str) -> remux_sdks::remux::DeviceProfile {
        serde_json::from_value(json!({
            "Name": name,
            "DirectPlayProfiles": [],
            "TranscodingProfiles": [],
            "CodecProfiles": [],
            "SubtitleProfiles": []
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn capabilities_full_stores_nonempty_profile_and_preserves_it_on_empty_updates()
     {
        let (server, guard, token) = authenticated_server().await;
        let profile = browser_profile("Remux Web");
        post_capabilities_full(
            &server,
            &token,
            json!({
                "PlayableMediaTypes": ["Video"],
                "SupportedCommands": [],
                "SupportsMediaControl": false,
                "SupportsPersistentIdentifier": true,
                "DeviceProfile": profile,
                "AppStoreUrl": "https://example.test/store",
                "IconUrl": "https://example.test/icon.png"
            }),
        )
        .await;

        let mut device = crate::db::auth::Device::get_by_access_token(
            &guard
                .0
                .db,
            &token,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            device
                .parsed_device_profile()
                .unwrap()
                .name
                .as_deref(),
            Some("Remux Web")
        );
        let stored_caps = serde_json::to_value(
            device
                .parsed_capabilities()
                .unwrap(),
        )
        .unwrap();
        assert!(
            !stored_caps
                .as_object()
                .unwrap()
                .contains_key("DeviceProfile"),
            "the profile is stored only in devices.device_profile: {stored_caps}"
        );
        assert_eq!(stored_caps["AppStoreUrl"], "https://example.test/store");
        assert_eq!(stored_caps["IconUrl"], "https://example.test/icon.png");

        // Neither an omitted field nor an explicitly empty profile clears the
        // useful profile learned during startup.
        post_capabilities_full(
            &server,
            &token,
            json!({ "PlayableMediaTypes": ["Video"] }),
        )
        .await;
        post_capabilities_full(&server, &token, json!({ "DeviceProfile": {} })).await;

        device = crate::db::auth::Device::get_by_access_token(
            &guard
                .0
                .db,
            &token,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            device
                .parsed_device_profile()
                .unwrap()
                .name
                .as_deref(),
            Some("Remux Web")
        );
    }

    #[tokio::test]
    async fn capabilities_full_profile_write_is_scoped_to_the_authenticated_user() {
        let (server, guard, token) = authenticated_server().await;
        let mut second_user = crate::db::User::new_with_password(
            String::new(),
            "second-user".to_string(),
            "password",
            None,
        )
        .unwrap();
        second_user
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        // Authentication creates the same DeviceId under the second user's
        // separate (user_id, id) device key.
        let response = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "second-user", "Pw": "password" }))
            .await;
        response.assert_status_ok();
        let second_token = response.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let second_profile = browser_profile("Second user's profile");
        crate::db::auth::Device::save_device_profile(
            &guard
                .0
                .db,
            second_user.id,
            "test-device",
            &second_profile,
        )
        .await
        .unwrap();

        post_capabilities_full_to(
            &server,
            &token,
            "/sessions/test-device/capabilities/full",
            json!({ "DeviceProfile": browser_profile("First user's profile") }),
        )
        .await;

        let first_device = crate::db::auth::Device::get_by_access_token(
            &guard
                .0
                .db,
            &token,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            first_device
                .parsed_device_profile()
                .unwrap()
                .name
                .as_deref(),
            Some("First user's profile")
        );

        let second_device = crate::db::auth::Device::get_by_access_token(
            &guard
                .0
                .db,
            &second_token,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            second_device
                .parsed_device_profile()
                .unwrap()
                .name
                .as_deref(),
            Some("Second user's profile")
        );
    }

    /// The release that played is judged by its own probed length, which can
    /// differ from the item's metadata runtime (another cut, or a runtime that
    /// counts something else).
    #[tokio::test]
    async fn a_stop_is_judged_against_the_played_release_length() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = seed_movie(&ctx.0).await;
        let runtime = media
            .runtime
            .unwrap();
        let mut release = insert_test_source(&ctx.0).await;
        release
            .probe_data
            .as_mut()
            .unwrap()
            .run_time_ticks = Some(runtime / 2 * 10_000_000);
        release
            .save(
                &ctx.0
                    .db,
            )
            .await
            .unwrap();
        let user = crate::db::User::get_by_username(
            &ctx.0
                .db,
            "test",
        )
        .await
        .unwrap()
        .unwrap();
        // 97 % of the release, under half of the metadata runtime.
        let position_ticks = runtime / 2 * 97 / 100 * 10_000_000;

        let stop = |source: Option<String>| {
            let mut body = json!({
                "ItemId": media.id.simple().to_string(),
                "PositionTicks": position_ticks,
                "CanSeek": true,
                "IsPaused": false,
                "IsMuted": false,
            });
            if let Some(source) = source {
                body["MediaSourceId"] = json!(source);
            }
            server
                .post("/sessions/playing/stopped")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&body)
        };
        let played = || async {
            crate::db::UserMediaState::get_by_user_and_media(
                &ctx.0
                    .db,
                &user,
                &media,
            )
            .await
            .unwrap()
            .is_some_and(|state| {
                state
                    .played_at
                    .is_some()
            })
        };

        stop(None)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert!(!played().await, "against the runtime it is half watched");

        stop(Some(
            release
                .id
                .simple()
                .to_string(),
        ))
        .await
        .assert_status(StatusCode::NO_CONTENT);
        assert!(
            played().await,
            "against the release that played it is watched"
        );
    }

    /// Some clients never call `/sessions/playing` or
    /// `/sessions/playing/progress`; their only report is the stop, carrying
    /// the item id and position but no `PlaySessionId`. That report must still
    /// create a resume point, as it does on Jellyfin.
    #[tokio::test]
    async fn stop_report_without_play_session_creates_resume_point() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = seed_movie(&ctx.0).await;
        let item_id = media
            .id
            .simple()
            .to_string();
        let position_ticks: i64 = 600 * 10_000_000;

        let resp = server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": item_id,
                "PositionTicks": position_ticks,
                "CanSeek": true,
                "IsPaused": false,
                "IsMuted": false,
            }))
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);

        let resp = server
            .get("/users/me/items/resume")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let items = body["Items"]
            .as_array()
            .unwrap();
        assert_eq!(
            items.len(),
            1,
            "a session-less stop report must still land in Continue Watching"
        );
        assert_eq!(
            items[0]["Id"]
                .as_str()
                .unwrap(),
            item_id
        );
        assert_eq!(
            items[0]["UserData"]["PlaybackPositionTicks"]
                .as_i64()
                .unwrap(),
            position_ticks
        );
    }

    /// A session-less stop under the resume threshold on an item with no prior
    /// state must leave no trace: no resume point, and no `LastPlayedDate`
    /// either — Jellyfin only writes that on playback start, which such a
    /// client never sends, and some clients render "last played, position 0, not
    /// played" as a fully watched episode.
    #[tokio::test]
    async fn abandoned_stop_report_without_play_session_leaves_no_state() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = seed_movie(&ctx.0).await;
        let item_id = media
            .id
            .simple()
            .to_string();
        // 60 s into a 6000 s movie: 1 %, under the 5 % default.
        let resp = server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": item_id,
                "PositionTicks": 60 * 10_000_000i64,
                "CanSeek": true,
                "IsPaused": false,
                "IsMuted": false,
            }))
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);

        let resp = server
            .get(&format!("/items/{item_id}"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let user_data = &body["UserData"];
        assert_eq!(user_data["PlaybackPositionTicks"].as_i64(), Some(0));
        assert_eq!(user_data["Played"].as_bool(), Some(false));
        assert!(
            user_data["LastPlayedDate"].is_null(),
            "no LastPlayedDate for an abandoned session-less play: {user_data}"
        );
    }

    /// A stop may arrive after the in-memory playback session was evicted. If
    /// it carries no position, it must not replace the position already saved
    /// by a progress report with zero.
    #[tokio::test]
    async fn positionless_stop_after_session_eviction_preserves_resume_point() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = seed_movie(&ctx.0).await;
        let item_id = media
            .id
            .simple()
            .to_string();
        let play_session_id = "evicted-play-session";
        let position_ticks: i64 = 600 * 10_000_000;

        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": item_id,
                "PlaySessionId": play_session_id,
                "PositionTicks": 0,
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        server
            .post("/sessions/playing/progress")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": item_id,
                "PlaySessionId": play_session_id,
                "PositionTicks": position_ticks,
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // A new playback from the same device evicts the old in-memory
        // session. The progress position has already been persisted.
        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": item_id,
                "PlaySessionId": "replacement-session",
                "PositionTicks": 0,
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": item_id,
                "PlaySessionId": play_session_id,
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let response = server
            .get("/users/me/items/resume")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        response.assert_status_ok();
        let body: serde_json::Value = response.json();
        let item = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Id"].as_str() == Some(item_id.as_str()))
            .expect("evicted playback should remain in Continue Watching");
        assert_eq!(
            item["UserData"]["PlaybackPositionTicks"].as_i64(),
            Some(position_ticks),
            "a positionless stop after eviction must not clear saved progress"
        );
    }

    /// A `/sessions/playing` report is the actual playback-start event.
    /// Per the comment on `UserMediaState::update_playback`, Jellyfin's
    /// `LastPlayedDate` is meant to come from playback start (a stop never
    /// writes it — see `abandoned_stop_report_without_play_session_leaves_no_state`
    /// above) — so starting playback must record it immediately, otherwise an
    /// item that's only ever been started (never finished, never stopped
    /// past the resume threshold) has no timestamp at all and DatePlayed-sorted
    /// lists (Continue Watching, Next Up) can't rank it by recency.
    #[tokio::test]
    async fn playback_start_sets_last_played_date() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = seed_movie(&ctx.0).await;
        let item_id = media
            .id
            .simple()
            .to_string();

        let resp = server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": item_id,
                "PositionTicks": 60 * 10_000_000i64,
                "CanSeek": true,
                "IsPaused": false,
                "IsMuted": false,
            }))
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);

        let resp = server
            .get(&format!("/items/{item_id}"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let user_data = &body["UserData"];
        assert!(
            !user_data["LastPlayedDate"].is_null(),
            "playback start must set LastPlayedDate: {user_data}"
        );
    }

    type Transcode = Arc<tokio::sync::RwLock<TranscodeSession>>;

    /// Records the playback events a connected tracker is sent.
    #[derive(Default)]
    struct RecordingTracker(std::sync::Mutex<Vec<&'static str>>);

    impl RecordingTracker {
        fn sent(&self) -> Vec<&'static str> {
            self.0
                .lock()
                .unwrap()
                .clone()
        }
    }

    impl crate::addons::AddonKind for RecordingTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait::async_trait]
    impl MediaTrackerAddon for RecordingTracker {
        fn capabilities(&self) -> MediaTrackerCapabilities {
            MediaTrackerCapabilities {
                supported_events: vec![
                    MediaTrackerEventKind::PlaybackStart,
                    MediaTrackerEventKind::PlaybackProgress,
                ],
                ..Default::default()
            }
        }

        async fn on_event(
            &self,
            event: &MediaTrackerEvent,
            _target: &MediaTrackerTarget,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<()> {
            let name = match event {
                MediaTrackerEvent::PlaybackStart { .. } => "start",
                MediaTrackerEvent::PlaybackProgress {
                    is_paused: true, ..
                } => "pause",
                MediaTrackerEvent::PlaybackProgress {
                    is_paused: false, ..
                } => "resume",
                _ => "other",
            };
            self.0
                .lock()
                .unwrap()
                .push(name);
            Ok(())
        }
    }

    /// Clients report progress every few seconds, playing or paused. Only a
    /// change of pause state reaches a tracker, so a pause, a resume and a
    /// second pause each arrive once and plain progress costs nothing.
    #[tokio::test]
    async fn pause_resume_pause_reach_a_tracker_once_each_and_plain_progress_never() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let tracker = Arc::new(RecordingTracker::default());
        let addon = crate::integration_test::register_media_tracker(
            ctx,
            "recording",
            tracker.clone(),
        )
        .await;
        crate::db::UserMediaTracker::new(
            test_user_id(ctx).await,
            addon.id,
            Default::default(),
            vec![
                MediaTrackerEventKind::PlaybackStart,
                MediaTrackerEventKind::PlaybackProgress,
            ],
        )
        .upsert(&ctx.db)
        .await
        .unwrap();
        let item = seed_movie(ctx)
            .await
            .id;
        let state = |minutes: i64, paused: bool| {
            json!({
                "ItemId": item,
                "PlaySessionId": "psid",
                "PositionTicks": minutes * 60 * 10_000_000i64,
                "IsPaused": paused,
            })
        };
        let arrived = async |n: usize| {
            for _ in 0..200 {
                if tracker
                    .sent()
                    .len()
                    >= n
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };

        report(&server, &auth, "/sessions/playing", state(0, false)).await;
        arrived(1).await;
        for (minutes, paused, expected) in [
            (1, false, 1),
            (2, false, 1),
            (3, true, 2),
            (3, true, 2),
            (4, false, 3),
            (5, false, 3),
            (6, true, 4),
            (6, true, 4),
        ] {
            report(
                &server,
                &auth,
                "/sessions/playing/progress",
                state(minutes, paused),
            )
            .await;
            arrived(expected).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(tracker.sent(), ["start", "pause", "resume", "pause"]);
    }

    async fn test_user_id(ctx: &AppContext) -> Uuid {
        crate::db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap()
            .id
    }

    /// What master.m3u8 attaches for `psid` on the test device, without
    /// spawning ffmpeg.
    async fn attach_transcode(
        ctx: &AppContext,
        dir: &std::path::Path,
        psid: &str,
        user: Uuid,
        item: Uuid,
    ) -> Transcode {
        let ts = TranscodeSession::new(
            psid.to_string(),
            user,
            item,
            item,
            String::new(),
            dir.join(psid),
            "h264".into(),
            "aac".into(),
            None,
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
        );
        assert!(
            ctx.sessions
                .attach_transcode(psid, "test-device", ts.clone())
                .await
        );
        ts
    }

    /// The player's master.m3u8 request for `item` under `psid`.
    async fn request_hls(server: &TestServer, auth: &str, item: Uuid, psid: &str) {
        server
            .get(&format!("/videos/{item}/master.m3u8?PlaySessionId={psid}"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(auth).unwrap(),
            )
            .await
            .assert_status_ok();
    }

    async fn report(
        server: &TestServer,
        auth: &str,
        path: &str,
        body: serde_json::Value,
    ) {
        server
            .post(path)
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(auth).unwrap(),
            )
            .json(&body)
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }

    /// The test device's entry in `/Sessions`.
    async fn device_session(
        server: &TestServer,
        auth: &str,
    ) -> crate::api::SessionInfoDto {
        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let mut sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        sessions.remove(0)
    }

    async fn stopped(ts: &Transcode) -> bool {
        ts.read()
            .await
            .stopped
    }

    /// A client retrying under a new PlaySessionId without DELETE
    /// /Videos/ActiveEncodings left one ffmpeg per attempt running. The
    /// retry's master.m3u8 stops the old transcode; another user's transcode
    /// of the item on the same device is kept.
    #[tokio::test]
    async fn a_retry_stops_the_old_transcode_but_not_another_users() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let item = insert_test_source(ctx)
            .await
            .id;
        server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "Name": "other", "Password": "other" }))
            .await
            .assert_status_ok();
        // Signed in on the same device.
        let other_token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "other", "Pw": "other" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();

        request_hls(
            &server,
            &auth_header_with_token(&other_token),
            item,
            "other",
        )
        .await;
        request_hls(&server, &auth, item, "first").await;
        let other = ctx
            .sessions
            .get_transcode("other")
            .unwrap();
        let first = ctx
            .sessions
            .get_transcode("first")
            .unwrap();
        request_hls(&server, &auth, item, "retry").await;

        assert!(stopped(&first).await);
        assert!(
            !stopped(
                &ctx.sessions
                    .get_transcode("retry")
                    .unwrap()
            )
            .await
        );
        assert!(!stopped(&other).await);
        ctx.sessions
            .stop_all()
            .await;
    }

    /// A session's UserId is the user's Id as `/Users` and the sign-in give it,
    /// without dashes: jellyfin-web, Jellystat and Streamystats find a
    /// session's user by comparing the two as text.
    #[tokio::test]
    async fn a_sessions_user_id_is_the_users_id() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let me: serde_json::Value = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        let user_id = me["Id"]
            .as_str()
            .unwrap();
        assert!(!user_id.contains('-'));

        // As text, since `SessionInfoDto` reads either form.
        let sessions: serde_json::Value = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json();
        assert_eq!(sessions[0]["UserId"], user_id);

        let signed_in: serde_json::Value = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "test", "Pw": "test" }))
            .await
            .json();
        assert_eq!(signed_in["SessionInfo"]["UserId"], signed_in["User"]["Id"]);
    }

    /// Jellyfin writes no null properties, so a session that plays nothing has
    /// no NowPlayingItem at all. Jellystat reads a null one as a play.
    #[tokio::test]
    async fn an_idle_session_leaves_out_its_empty_fields() {
        let (server, _guard, token) = authenticated_server().await;
        let sessions: serde_json::Value = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await
            .json();
        let session = sessions[0]
            .as_object()
            .unwrap();
        assert!(session.contains_key("PlayState"));
        assert!(!session.contains_key("NowPlayingItem"));
        let nulls: Vec<_> = session
            .iter()
            .filter(|(_, value)| value.is_null())
            .map(|(key, _)| key)
            .collect();
        assert!(nulls.is_empty(), "{nulls:?}");
    }

    /// Someone who may not control other users' sessions still gets their own
    /// from `ControllableByUserId`, now that a session's UserId has no dashes.
    #[tokio::test]
    async fn controllable_sessions_of_a_user_who_cant_control_others() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let other: serde_json::Value = server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "Name": "other", "Password": "other" }))
            .await
            .json();
        let other_id = other["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let other_token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "other", "Pw": "other" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        for t in [&token, &other_token] {
            post_capabilities_full(
                &server,
                t,
                json!({ "PlayableMediaTypes": ["Video"], "SupportsMediaControl": true }),
            )
            .await;
        }

        let controllable = |uid: String, t: String| {
            let server = &server;
            async move {
                server
                    .get("/sessions")
                    .add_query_param("ControllableByUserId", uid)
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(&auth_header_with_token(&t)).unwrap(),
                    )
                    .await
                    .json::<Vec<crate::api::SessionInfoDto>>()
            }
        };
        let own = controllable(other_id.clone(), other_token.clone()).await;
        assert_eq!(own.len(), 1);
        let other_id = Uuid::parse_str(&other_id).unwrap();
        assert_eq!(own[0].user_id, other_id);
        // The dashed form names the same user.
        let dashed = other_id
            .hyphenated()
            .to_string();
        assert_eq!(
            controllable(dashed, other_token)
                .await
                .len(),
            1
        );
    }

    /// A client reporting without PlaySessionId gets a start under a random
    /// id, which leaves master.m3u8's transcode unreported. Its stop must
    /// still end that transcode.
    #[tokio::test]
    async fn a_stop_without_play_session_ends_the_unreported_transcode() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let item = insert_test_source(ctx)
            .await
            .id;

        request_hls(&server, &auth, item, "hls").await;
        let ts = ctx
            .sessions
            .get_transcode("hls")
            .unwrap();
        let start = json!({ "ItemId": item, "PlayMethod": "Transcode" });
        report(&server, &auth, "/sessions/playing", start).await;
        let stop = json!({ "ItemId": item });
        report(&server, &auth, "/sessions/playing/stopped", stop).await;

        assert!(stopped(&ts).await);
    }

    /// master.m3u8 runs before the start report. As on Jellyfin, `/Sessions`
    /// shows nothing playing until that report; a report without a
    /// PlaySessionId then shows its item, and must not stop the transcode.
    #[tokio::test]
    async fn sessions_show_a_playback_only_once_it_is_reported() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let dir = tempfile::tempdir().unwrap();
        let user = test_user_id(ctx).await;
        let item = Uuid::new_v4();

        let ts = attach_transcode(ctx, dir.path(), "hls", user, item).await;
        assert!(
            device_session(&server, &auth)
                .await
                .now_playing_item
                .is_none()
        );

        let start = json!({ "ItemId": item, "PlayMethod": "Transcode" });
        report(&server, &auth, "/sessions/playing", start).await;

        assert_eq!(
            device_session(&server, &auth)
                .await
                .now_playing_item
                .map(|i| i.id),
            Some(item)
        );
        assert!(!stopped(&ts).await);
    }

    /// A movie with two sources; returns it and the second source's id.
    async fn movie_with_two_sources(ctx: &AppContext) -> (crate::db::Media, Uuid) {
        let movie = seed_movie(ctx).await;
        let mut second = None;
        for (idx, title) in ["1080p WEB-DL", "2160p BluRay"]
            .into_iter()
            .enumerate()
        {
            let mut source = insert_test_source(ctx).await;
            source.id = Uuid::new_v4();
            source.title = title.to_string();
            source.parent_id = Some(movie.id);
            source.idx = Some(idx as i64);
            source
                .save(&ctx.db)
                .await
                .unwrap();
            second = Some(source.id);
        }
        (movie, second.unwrap())
    }

    /// The now-playing item's source is the version being played, not a stub.
    #[tokio::test]
    async fn sessions_show_the_played_source() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let (movie, played) = movie_with_two_sources(ctx).await;

        let start = json!({
            "ItemId": movie.id,
            "MediaSourceId": played.simple().to_string(),
            "PlayMethod": "DirectPlay",
        });
        report(&server, &auth, "/sessions/playing", start).await;

        let sources = device_session(&server, &auth)
            .await
            .now_playing_item
            .and_then(|i| i.media_sources)
            .unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, movie.id);
        assert_eq!(
            sources[0]
                .name
                .as_deref(),
            Some("2160p BluRay")
        );
        assert!(
            !sources[0]
                .media_streams
                .is_empty()
        );
    }

    /// An auto-play answer stamps the item's id on the first source, so the
    /// client reports that; the release PlaybackInfo selected is shown.
    #[tokio::test]
    async fn sessions_show_the_release_selected_for_an_auto_play() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let (movie, selected) = movie_with_two_sources(ctx).await;
        ctx.store
            .save(
                crate::store_keys::session_selected_stream("autoplay", movie.id),
                selected,
                std::time::Duration::from_secs(60),
            );

        let start = json!({
            "ItemId": movie.id,
            "MediaSourceId": movie.id.simple().to_string(),
            "PlaySessionId": "autoplay",
            "PlayMethod": "DirectPlay",
        });
        report(&server, &auth, "/sessions/playing", start).await;

        let sources = device_session(&server, &auth)
            .await
            .now_playing_item
            .and_then(|i| i.media_sources)
            .unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(
            sources[0]
                .name
                .as_deref(),
            Some("2160p BluRay")
        );
    }

    /// jellyfin-web's audio switch during a transcode: new PlaySessionId and
    /// transcode, DELETE of the old encoding, then progress only under the
    /// new id. That progress makes the new id the user's playback, and
    /// `/Sessions` follows its position and pause state.
    #[tokio::test]
    async fn sessions_follow_a_stream_switch_reported_by_progress_only() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let dir = tempfile::tempdir().unwrap();
        let user = test_user_id(ctx).await;
        let item = Uuid::new_v4();
        let source = Uuid::new_v4()
            .simple()
            .to_string();

        attach_transcode(ctx, dir.path(), "before", user, item).await;
        let start = json!({
            "ItemId": item,
            "PlaySessionId": "before",
            "PlayMethod": "Transcode",
            "PositionTicks": 100_000_000,
        });
        report(&server, &auth, "/sessions/playing", start).await;
        attach_transcode(ctx, dir.path(), "after", user, item).await;
        server
            .delete("/videos/activeencodings?PlaySessionId=before")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let progress = json!({
            "ItemId": item,
            "PlaySessionId": "after",
            "MediaSourceId": source,
            "PlayMethod": "Transcode",
            "PositionTicks": 900_000_000,
            "IsPaused": true,
        });
        report(&server, &auth, "/sessions/playing/progress", progress).await;

        let play_state = device_session(&server, &auth)
            .await
            .play_state
            .unwrap();
        assert_eq!(play_state.position_ticks, Some(900_000_000));
        assert!(play_state.is_paused);
        let after = ctx
            .sessions
            .get("after")
            .unwrap();
        assert_eq!(after.user_id, user);
        assert_eq!(after.media_source_id, Some(source));

        // The old id would count as a second playback until reaped as idle.
        assert_eq!(
            ctx.sessions
                .active_session_ids(),
            ["after"]
        );
    }

    async fn saved_position(ctx: &AppContext, movie: &crate::db::Media) -> i64 {
        let user = crate::db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        crate::db::UserMediaState::get_or_new(&ctx.db, &user, movie)
            .await
            .unwrap()
            .playback_position
    }

    /// jellyfin-web turning burned-in subtitles off: the new PlaySessionId is
    /// for direct play, so no transcode announced it and progress is the first
    /// Remux hears of it. As in Jellyfin, the report is the device's playback.
    #[tokio::test]
    async fn a_switch_to_direct_play_takes_over_the_playback() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let dir = tempfile::tempdir().unwrap();
        let user = test_user_id(ctx).await;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let playing = |psid: &str, method: &str, seconds: i64| {
            json!({
                "ItemId": movie.id,
                "PlaySessionId": psid,
                "PlayMethod": method,
                "PositionTicks": seconds * 10_000_000,
            })
        };

        attach_transcode(ctx, dir.path(), "before", user, movie.id).await;
        report(
            &server,
            &auth,
            "/sessions/playing",
            playing("before", "Transcode", 0),
        )
        .await;
        report(
            &server,
            &auth,
            "/sessions/playing/progress",
            playing("after", "DirectPlay", 600),
        )
        .await;

        assert_eq!(
            ctx.sessions
                .active_session_ids(),
            ["after"]
        );
        let play_state = device_session(&server, &auth)
            .await
            .play_state
            .unwrap();
        assert_eq!(play_state.position_ticks, Some(6_000_000_000));
        assert_eq!(saved_position(ctx, &movie).await, 600);

        // Reports that were still on their way don't bring either back.
        report(
            &server,
            &auth,
            "/sessions/playing/progress",
            playing("before", "Transcode", 10),
        )
        .await;
        assert_eq!(
            ctx.sessions
                .active_session_ids(),
            ["after"]
        );
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            playing("after", "DirectPlay", 700),
        )
        .await;
        report(
            &server,
            &auth,
            "/sessions/playing/progress",
            playing("after", "DirectPlay", 650),
        )
        .await;
        assert!(
            ctx.sessions
                .active_session_ids()
                .is_empty()
        );
        assert_eq!(saved_position(ctx, &movie).await, 700);

        // The id can be played again.
        report(
            &server,
            &auth,
            "/sessions/playing",
            playing("after", "DirectPlay", 0),
        )
        .await;
        report(
            &server,
            &auth,
            "/sessions/playing/progress",
            playing("after", "DirectPlay", 800),
        )
        .await;
        assert_eq!(saved_position(ctx, &movie).await, 800);
    }

    /// Remux restarted while a client was playing: its reports go on, and so
    /// does the playback.
    #[tokio::test]
    async fn progress_after_a_restart_goes_on() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let movie = crate::integration_test::seed_movie(ctx).await;
        report(
            &server,
            &auth,
            "/sessions/playing/progress",
            json!({
                "ItemId": movie.id,
                "PlaySessionId": "from-before",
                "PlayMethod": "DirectPlay",
                "PositionTicks": 6_000_000_000_i64,
            }),
        )
        .await;
        assert_eq!(
            ctx.sessions
                .active_session_ids(),
            ["from-before"]
        );
        assert_eq!(saved_position(ctx, &movie).await, 600);
    }

    /// A stop before master.m3u8's transcode spawns ffmpeg (#613) leaves it
    /// never started.
    #[tokio::test]
    async fn a_stop_before_the_first_spawn_prevents_it() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let dir = tempfile::tempdir().unwrap();
        let nil = Uuid::nil();
        let ts = attach_transcode(ctx, dir.path(), "early", nil, nil).await;

        server
            .delete("/videos/activeencodings?PlaySessionId=early")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await
            .assert_status(StatusCode::NO_CONTENT);
        crate::playback::engine::start_transcode(
            ts.clone(),
            crate::playback::engine::TranscodeParams {
                output_dir: dir
                    .path()
                    .join("early"),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Starting marks it Running before it spawns the ffmpeg loop.
        assert_eq!(
            ts.read()
                .await
                .state,
            crate::playback::session::TranscodeState::Starting
        );
    }

    /// Exiting runs no destructors, so shutdown first stops every transcode
    /// and refuses new ones, until a failed restart reopens.
    #[tokio::test]
    async fn stop_all_stops_every_transcode_and_refuses_new_ones_until_reopened() {
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let dir = tempfile::tempdir().unwrap();
        let nil = Uuid::nil();
        let ts = attach_transcode(ctx, dir.path(), "running", nil, nil).await;

        ctx.sessions
            .stop_all()
            .await;

        assert!(stopped(&ts).await);
        assert!(
            ctx.sessions
                .get("running")
                .is_none()
        );
        assert!(
            !ctx.sessions
                .attach_transcode("late", "test-device", ts.clone())
                .await
        );
        // As /System/Restart does when the new process fails to spawn.
        ctx.sessions
            .reopen();
        assert!(
            ctx.sessions
                .attach_transcode("after", "test-device", ts)
                .await
        );
    }

    async fn seed_stream_with_outro(
        ctx: &crate::AppContext,
        parent_id: Uuid,
        runtime_secs: i64,
        outro_start_secs: Option<i64>,
    ) -> db::Media {
        use remux_sdks::remux::{MediaSegments, MediaSourceInfo, Segment};
        let segments = outro_start_secs.map(|s| MediaSegments {
            outro: Some(Segment {
                start_ticks: s * 10_000_000,
                end_ticks: runtime_secs * 10_000_000,
            }),
            ..Default::default()
        });
        let mut stream = db::Media {
            kind: db::MediaKind::Stream,
            parent_id: Some(parent_id),
            runtime: Some(runtime_secs),
            probe_data: Some(MediaSourceInfo {
                run_time_ticks: Some(runtime_secs * 10_000_000),
                segments,
                ..Default::default()
            }),
            ..Default::default()
        };
        stream
            .save(&ctx.db)
            .await
            .unwrap();
        stream
    }

    async fn resume_ids(
        server: &axum_test::TestServer,
        auth: &str,
        user_id: Uuid,
    ) -> Vec<String> {
        let resp: serde_json::Value = server
            .get(&format!("/users/{user_id}/items/resume"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(auth).unwrap(),
            )
            .await
            .json();
        resp["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|it| {
                it["Id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .map(|id| id.to_string())
            })
            .collect()
    }

    #[tokio::test]
    async fn stop_in_outro_marks_episode_played_and_clears_resume() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();

        let mut series = db::Media {
            kind: db::MediaKind::Series,
            title: "Test Series".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(9_001_001),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(&ctx.db)
            .await
            .unwrap();
        let mut ep = crate::integration_test::seed_movie(ctx).await;
        ep.kind = db::MediaKind::Episode;
        ep.grandparent_id = Some(series.id);
        ep.parent_id = Some(series.id);
        ep.parent_idx = Some(1);
        ep.idx = Some(1);
        ep.runtime = Some(1000);
        ep.save(&ctx.db)
            .await
            .unwrap();
        // Outro starts at 800s (80% < 90% MaxResumePct).
        let stream = seed_stream_with_outro(ctx, ep.id, 1000, Some(800)).await;

        let psid = "ep-outro-1";
        report(
            &server,
            &auth,
            "/sessions/playing",
            json!({
                "ItemId": ep.id,
                "MediaSourceId": stream.id.to_string(),
                "PlaySessionId": psid,
                "PositionTicks": 0,
            }),
        )
        .await;

        // Progress in outro does NOT mark played before stop.
        report(
            &server,
            &auth,
            "/sessions/playing/progress",
            json!({
                "ItemId": ep.id,
                "MediaSourceId": stream.id.to_string(),
                "PlaySessionId": psid,
                "PositionTicks": 820_i64 * 10_000_000,
            }),
        )
        .await;
        let mid_state = db::UserMediaState::get_or_new(&ctx.db, &user, &ep)
            .await
            .unwrap();
        assert!(
            mid_state
                .played_at
                .is_none()
        );
        assert_eq!(mid_state.playback_position, 820);

        // Stopping in outro marks played and removes from Continue Watching.
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": ep.id,
                "MediaSourceId": stream.id.to_string(),
                "PlaySessionId": psid,
                "PositionTicks": 820_i64 * 10_000_000,
            }),
        )
        .await;
        let final_state = db::UserMediaState::get_or_new(&ctx.db, &user, &ep)
            .await
            .unwrap();
        assert!(
            final_state
                .played_at
                .is_some()
        );
        assert_eq!(final_state.playback_position, 0);
        assert!(
            !resume_ids(&server, &auth, user.id)
                .await
                .contains(
                    &ep.id
                        .to_string()
                )
        );
    }

    #[tokio::test]
    async fn stop_before_outro_keeps_episode_resumable() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();

        let mut series = db::Media {
            kind: db::MediaKind::Series,
            title: "Test Series".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(9_001_001),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(&ctx.db)
            .await
            .unwrap();
        let mut ep = crate::integration_test::seed_movie(ctx).await;
        ep.kind = db::MediaKind::Episode;
        ep.grandparent_id = Some(series.id);
        ep.parent_id = Some(series.id);
        ep.parent_idx = Some(1);
        ep.idx = Some(1);
        ep.runtime = Some(1000);
        ep.save(&ctx.db)
            .await
            .unwrap();
        let stream = seed_stream_with_outro(ctx, ep.id, 1000, Some(800)).await;

        report(
            &server,
            &auth,
            "/sessions/playing",
            json!({
                "ItemId": ep.id,
                "MediaSourceId": stream.id.to_string(),
                "PlaySessionId": "ep-before-outro",
                "PositionTicks": 0,
            }),
        )
        .await;
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": ep.id,
                "MediaSourceId": stream.id.to_string(),
                "PlaySessionId": "ep-before-outro",
                "PositionTicks": 750_i64 * 10_000_000,
            }),
        )
        .await;

        let state = db::UserMediaState::get_or_new(&ctx.db, &user, &ep)
            .await
            .unwrap();
        assert!(
            state
                .played_at
                .is_none()
        );
        assert_eq!(state.playback_position, 750);
        assert!(
            resume_ids(&server, &auth, user.id)
                .await
                .contains(
                    &ep.id
                        .to_string()
                )
        );
    }

    #[tokio::test]
    async fn stop_uses_only_the_played_releases_outro_for_multi_cut_movies() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();

        let mut movie = crate::integration_test::seed_movie(ctx).await;
        movie.runtime = Some(10800);
        movie
            .save(&ctx.db)
            .await
            .unwrap();
        // Short theatrical cut: 7200s, outro at 6600s (110m).
        let _short_cut = seed_stream_with_outro(ctx, movie.id, 7200, Some(6600)).await;
        // Long extended cut: 10800s, outro at 9000s (150m).
        let long_cut = seed_stream_with_outro(ctx, movie.id, 10800, Some(9000)).await;
        // Unprobed third release: 10800s, no outro.
        let unprobed = seed_stream_with_outro(ctx, movie.id, 10800, None).await;

        // Stopping with no MediaSourceId (unknown release) at 115m (6900s) must NOT borrow theatrical's 110m outro.
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": movie.id,
                "PositionTicks": 6900_i64 * 10_000_000,
            }),
        )
        .await;
        assert!(
            db::UserMediaState::get_or_new(&ctx.db, &user, &movie)
                .await
                .unwrap()
                .played_at
                .is_none()
        );

        // Playing unprobed release and stopping at 115m (6900s) must NOT borrow theatrical's 110m outro.
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": movie.id,
                "MediaSourceId": unprobed.id.to_string(),
                "PositionTicks": 6900_i64 * 10_000_000,
            }),
        )
        .await;
        assert!(
            db::UserMediaState::get_or_new(&ctx.db, &user, &movie)
                .await
                .unwrap()
                .played_at
                .is_none()
        );

        // Playing extended cut and stopping at 115m (6900s) stays unplayed.
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": movie.id,
                "MediaSourceId": long_cut.id.to_string(),
                "PositionTicks": 6900_i64 * 10_000_000,
            }),
        )
        .await;
        assert!(
            db::UserMediaState::get_or_new(&ctx.db, &user, &movie)
                .await
                .unwrap()
                .played_at
                .is_none()
        );

        // Playing extended cut and stopping at 151m (9060s < 90% of 10800s) marks played.
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": movie.id,
                "MediaSourceId": long_cut.id.to_string(),
                "PositionTicks": 9060_i64 * 10_000_000,
            }),
        )
        .await;
        let state = db::UserMediaState::get_or_new(&ctx.db, &user, &movie)
            .await
            .unwrap();
        assert!(
            state
                .played_at
                .is_some()
        );
        assert_eq!(state.playback_position, 0);
    }

    #[tokio::test]
    async fn stop_without_outro_keeps_max_resume_pct_and_device_stream_fallback() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();

        // No outro: 80% stays resumable, 91% marks played.
        let mut series = db::Media {
            kind: db::MediaKind::Series,
            title: "Test Series No Outro".into(),
            external_ids: db::ExternalIds {
                tmdb: Some(9_001_002),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(&ctx.db)
            .await
            .unwrap();
        let mut ep_no_outro = crate::integration_test::seed_movie(ctx).await;
        ep_no_outro.kind = db::MediaKind::Episode;
        ep_no_outro.grandparent_id = Some(series.id);
        ep_no_outro.parent_id = Some(series.id);
        ep_no_outro.parent_idx = Some(1);
        ep_no_outro.idx = Some(1);
        ep_no_outro.runtime = Some(1000);
        ep_no_outro
            .save(&ctx.db)
            .await
            .unwrap();
        let stream_no_outro =
            seed_stream_with_outro(ctx, ep_no_outro.id, 1000, None).await;

        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": ep_no_outro.id,
                "MediaSourceId": stream_no_outro.id.to_string(),
                "PositionTicks": 800_i64 * 10_000_000,
            }),
        )
        .await;
        assert!(
            db::UserMediaState::get_or_new(&ctx.db, &user, &ep_no_outro)
                .await
                .unwrap()
                .played_at
                .is_none()
        );

        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": ep_no_outro.id,
                "MediaSourceId": stream_no_outro.id.to_string(),
                "PositionTicks": 910_i64 * 10_000_000,
            }),
        )
        .await;
        assert!(
            db::UserMediaState::get_or_new(&ctx.db, &user, &ep_no_outro)
                .await
                .unwrap()
                .played_at
                .is_some()
        );

        // Auto-play via device_stream fallback (MediaSourceId == item_id).
        let mut ep_auto = db::Media {
            id: Uuid::new_v4(),
            title: "Auto-play Ep".into(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            parent_idx: Some(1),
            idx: Some(2),
            runtime: Some(1000),
            ..Default::default()
        };
        assert_ne!(ep_no_outro.id, ep_auto.id);
        assert!(
            db::UserMediaState::get_or_new(&ctx.db, &user, &ep_auto)
                .await
                .unwrap()
                .played_at
                .is_none()
        );
        ep_auto
            .save(&ctx.db)
            .await
            .unwrap();
        let stream_auto =
            seed_stream_with_outro(ctx, ep_auto.id, 1000, Some(800)).await;
        ctx.store
            .save(
                crate::store_keys::device_stream(ep_auto.id, "test-device"),
                stream_auto.id,
                std::time::Duration::from_secs(3600),
            );
        report(
            &server,
            &auth,
            "/sessions/playing/stopped",
            json!({
                "ItemId": ep_auto.id,
                "MediaSourceId": ep_auto.id.to_string(),
                "PositionTicks": 820_i64 * 10_000_000,
            }),
        )
        .await;
        assert!(
            db::UserMediaState::get_or_new(&ctx.db, &user, &ep_auto)
                .await
                .unwrap()
                .played_at
                .is_some()
        );
    }
}
