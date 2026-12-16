use crate::ids::UserId;
use anyhow::anyhow;
use axum::Json;

use super::subtitles::{
    SidecarSubtitleRoute, SubtitleDedupSettings, append_external_subtitles,
    drop_unsupported_embedded_subtitles_with_external_match,
    filter_external_subtitles_for_source, first_free_index, inject_sidecar_subtitles,
    local_sidecars, provider_filename, push_local_sidecars,
    save_sidecar_subtitle_routes, sidecar_block_start, without_sidecars,
};
use axum::{
    body::Body,
    extract::{Path, State},
    response::IntoResponse,
};
use axum_extra::extract::Query;
use headers;
use http::{Response, StatusCode};
use remux_macros::{get, post, query};
use remux_sdks::remux::VideoContainer;
use std::{io, sync::Arc};
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

use crate::{
    AppState, api, common,
    common::{TickUnit, ToRunTimeTicks},
    db,
    db::auth,
    playback::{codec::CodecTarget, engine::InputTrack, hw_accel},
    playback_session::{FfmpegTrack, ProgressiveProgress, ServedPlayback},
};

use crate::{
    IntoApiError, OptionExt,
    device_profile::SourceRankingContext,
    errors::LogErr,
    playback::{
        decision::{
            PlaybackConfig, PlaybackPermissions, TranscodeDecision,
            apply_subtitle_delivery, audio_is_passthrough, build_transcode_decision,
            selected_audio_stream,
        },
        engine::ProgressiveFormat,
    },
    services::{MediaResolveService, ProbeResult, StreamService, StreamServiceConfig},
};
use axum_anyhow::ApiResult as Result;

/// Per-source data gathered alongside each `MediaSourceInfo` in
/// `items_playbackinfo`, in the same order, until the capability sort has
/// settled the final source order.
struct SourceExtras {
    /// The source id its DeliveryUrls were built with, and its sidecar routes.
    subtitle_routes: (Uuid, Vec<SidecarSubtitleRoute>),
    /// Addon subtitles fetched for this source's release, before language
    /// capping and dedup.
    external_subtitles: Vec<crate::addons::SubtitleInfo>,
    /// The candidate stream as listed.
    stream_id: Uuid,
    /// The stream probed for the candidate; differs from `stream_id` after a
    /// probe fallback. Recorded for the source that plays so every playback
    /// endpoint serves the stream this answer describes.
    effective_stream_id: Uuid,
    /// The release the probed stream is from.
    effective_release: Release,
    /// The first index after every stream the probe found, before any was
    /// dropped for the device; addon subtitles are numbered from here.
    first_free: i64,
    /// Background extraction to start if this ends up the source that plays.
    /// Never started for the other candidates: on a remote source it reads
    /// the whole file.
    subtitle_prefetch: Option<SubtitlePrefetch>,
}

struct SubtitlePrefetch {
    input_url: String,
    probe: api::MediaSourceInfo,
    media_source_id: Uuid,
    stream_index: i64,
    delivery_format: String,
}

#[post("/items/{id}/playbackinfo")]
pub async fn items_playbackinfo(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(query): Query<api::PlaybackInfoQuery>,
    Json(payload): Json<api::PlaybackInfoQuery>,
) -> Result<impl IntoResponse> {
    // Some clients (e.g. Streamyfin for live TV) send these as query-string
    // params instead of body fields on this POST endpoint. Jellyfin's own
    // GetPostedPlaybackInfo merges the same way — query takes precedence,
    // body is the fallback — so we mirror that here rather than only
    // covering the handful of fields we happened to notice.
    let mut q = payload;
    q.user_id = query
        .user_id
        .or(q.user_id);
    q.max_streaming_bitrate = query
        .max_streaming_bitrate
        .or(q.max_streaming_bitrate);
    q.start_time_ticks = query
        .start_time_ticks
        .or(q.start_time_ticks);
    q.audio_stream_index = query
        .audio_stream_index
        .or(q.audio_stream_index);
    q.subtitle_stream_index = query
        .subtitle_stream_index
        .or(q.subtitle_stream_index);
    q.max_audio_channels = query
        .max_audio_channels
        .or(q.max_audio_channels);
    q.media_source_id = query
        .media_source_id
        .or(q.media_source_id);
    q.live_stream_id = query
        .live_stream_id
        .or(q.live_stream_id);
    q.auto_open_live_stream = query
        .auto_open_live_stream
        .or(q.auto_open_live_stream);
    q.enable_direct_play = query
        .enable_direct_play
        .or(q.enable_direct_play);
    q.enable_direct_stream = query
        .enable_direct_stream
        .or(q.enable_direct_stream);
    q.enable_transcoding = query
        .enable_transcoding
        .or(q.enable_transcoding);
    q.allow_video_stream_copy = query
        .allow_video_stream_copy
        .or(q.allow_video_stream_copy);
    q.allow_audio_stream_copy = query
        .allow_audio_stream_copy
        .or(q.allow_audio_stream_copy);
    q.device_profile = query
        .device_profile
        .or(q.device_profile);
    items_playbackinfo_inner(state, session, id, q).await
}

#[get("/items/{id}/playbackinfo")]
pub async fn items_playbackinfo_get(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(q): Query<api::PlaybackInfoQuery>,
) -> Result<impl IntoResponse> {
    items_playbackinfo_inner(state, session, id, q).await
}

/// Load remembered audio/subtitle stream selections for a user+item
/// (best-effort; failure means no recall).
async fn load_saved_selections(
    db: &sqlx::SqlitePool,
    user_id: &uuid::Uuid,
    media: Option<&crate::db::Media>,
) -> (
    Option<i64>,
    Option<i64>,
    remux_sdks::remux::RememberedLanguages,
) {
    let Some(media) = media else {
        return (None, None, Default::default());
    };
    let mut languages =
        crate::db::UserMediaState::remembered_languages(db, user_id, &media.id).await;
    match sqlx::query_as::<_, crate::db::UserMediaState>(
        "SELECT * FROM user_media_state WHERE user_id = ?1 AND media_id = ?2",
    )
    .bind(user_id)
    .bind(media.id)
    .fetch_optional(db)
    .await
    {
        Ok(Some(state)) => {
            let (audio, subtitle, source) = state.remembered_indexes();
            languages.indexes_source = source;
            (audio, subtitle, languages)
        }
        _ => (None, None, languages),
    }
}

fn apply_item_runtime_fallback(
    source: &mut api::MediaSourceInfo,
    item_runtime_seconds: Option<i64>,
) {
    if source
        .run_time_ticks
        .is_some_and(|ticks| ticks > 0)
    {
        return;
    }

    source.run_time_ticks = item_runtime_seconds
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| seconds.to_ticks(TickUnit::Seconds));
}

fn playback_original_language(
    item_language: Option<String>,
    selected_source_language: Option<String>,
) -> Option<String> {
    item_language.or(selected_source_language)
}

/// What PlaybackInfo and a download choose a source by, apart from the
/// device: the server's sort mode and stream-group setting, and the user's
/// stream filter, playback preferences and remembered tracks for the item. In
/// one place, so a download keeps serving what PlaybackInfo would play first.
struct SourceSelection {
    sort_mode: remux_sdks::remux::SortMediaSourcesMode,
    subtitle_mode: remux_sdks::remux::EmbeddedSubtitleHandling,
    show_ungrouped: bool,
    stream_filter: Option<remux_sdks::remux::StreamFilter>,
    user_id: Uuid,
    user_cfg: api::UserConfiguration,
    server_metadata_language: Option<String>,
    /// The item's own language, as ranking judges tracks by.
    original_language: Option<String>,
    saved_audio: Option<i64>,
    saved_subtitle: Option<i64>,
    saved_languages: remux_sdks::remux::RememberedLanguages,
    /// The user's bitrate limit, which caps any device's.
    bitrate_limit: Option<i64>,
    /// The server's and user's remuxing and transcoding settings.
    permissions: PlaybackPermissions,
    /// The item's series and season, when it is an episode.
    series_id: Option<Uuid>,
    season_id: Option<Uuid>,
    /// The add-on binge group the user was last given another episode of the
    /// series from.
    binge_group: Option<String>,
    /// The torrent the user was last given another episode of the season
    /// from, for add-ons that send no binge group.
    season_release: Option<String>,
}

impl SourceSelection {
    async fn load(
        ctx: &crate::AppContext,
        user: &db::User,
        id: Uuid,
        item_language: Option<String>,
        probe_cfg: &api::ServerConfiguration,
        subtitle_mode: remux_sdks::remux::EmbeddedSubtitleHandling,
        permissions: PlaybackPermissions,
    ) -> Self {
        let db = &ctx.db;
        let item = db::Media::get_by_id(db, &id)
            .await
            .ok()
            .flatten();
        let (saved_audio, saved_subtitle, saved_languages) =
            load_saved_selections(db, &user.id, item.as_ref()).await;
        let (series_id, season_id) = item
            .filter(|item| item.kind == db::MediaKind::Episode)
            .map(|item| (item.grandparent_id, item.parent_id))
            .unwrap_or_default();
        let remembered = |key: String| {
            ctx.store
                .get::<String>(key)
                .map(|value| value.to_string())
        };
        let binge_group = series_id.and_then(|series| {
            remembered(crate::store_keys::series_binge_group(user.id, series))
        });
        let season_release = season_id.and_then(|season| {
            remembered(crate::store_keys::season_release(user.id, season))
        });
        Self {
            sort_mode: probe_cfg
                .sort_media_sources
                .unwrap_or_default(),
            subtitle_mode,
            show_ungrouped: probe_cfg
                .stream_groups_show_ungrouped
                .unwrap_or(true),
            stream_filter: user
                .policy
                .as_ref()
                .and_then(|p| {
                    p.stream_filter
                        .clone()
                }),
            user_id: user.id,
            user_cfg: user
                .configuration
                .as_ref()
                .map(|c| {
                    c.0.clone()
                })
                .unwrap_or_default(),
            server_metadata_language: probe_cfg
                .preferred_metadata_language
                .clone(),
            original_language: playback_original_language(None, item_language),
            saved_audio,
            saved_subtitle,
            saved_languages,
            bitrate_limit: user.bitrate_limit(),
            permissions,
            series_id,
            season_id,
            binge_group,
            season_release,
        }
    }

    /// Keeps what the user was given this episode from as what the show's
    /// other episodes rank first, for a week: the add-on's binge group for
    /// the series and the torrent for the season.
    fn remember_release(&self, ctx: &crate::AppContext, release: &Release) {
        let ttl = std::time::Duration::from_secs(7 * 24 * 3600);
        if let (Some(series), Some(group)) = (self.series_id, &release.binge_group) {
            ctx.store
                .save(
                    crate::store_keys::series_binge_group(self.user_id, series),
                    group.clone(),
                    ttl,
                );
        }
        if let (Some(season), Some(hash)) = (self.season_id, &release.info_hash) {
            ctx.store
                .save(
                    crate::store_keys::season_release(self.user_id, season),
                    hash.clone(),
                    ttl,
                );
        }
    }

    fn service(
        &self,
        ctx: &crate::AppContext,
        item_id: Uuid,
        requested_id: Option<Uuid>,
    ) -> StreamService {
        StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id,
            requested_id,
            show_ungrouped: self.show_ungrouped,
            stream_filter: self
                .stream_filter
                .clone(),
            user_id: Some(self.user_id),
        })
    }

    /// The ranking for a device, or `None` when sorting is off (addon order).
    fn ranking<'a>(
        &self,
        device_profile: Option<&'a api::DeviceProfile>,
        is_4k_capable: bool,
        explicit_subtitle_index: Option<i64>,
        max_bitrate: Option<i64>,
    ) -> Option<SourceRankingContext<'a>> {
        (self.sort_mode != remux_sdks::remux::SortMediaSourcesMode::Disabled).then(
            || SourceRankingContext {
                permissions: self.permissions,
                mode: self.sort_mode,
                device_profile,
                is_4k_capable,
                subtitle_mode: self.subtitle_mode,
                explicit_subtitle_index,
                max_bitrate: max_bitrate
                    .into_iter()
                    .chain(self.bitrate_limit)
                    .min(),
            },
        )
    }

    fn prefs(
        &self,
        requested_audio: Option<i64>,
        requested_subtitle: Option<i64>,
    ) -> crate::services::DefaultStreamPrefs<'_> {
        crate::services::DefaultStreamPrefs {
            user_cfg: &self.user_cfg,
            server_metadata_language: self
                .server_metadata_language
                .as_deref(),
            original_language: self
                .original_language
                .as_deref(),
            requested_audio,
            requested_subtitle,
            remembered_audio: self.saved_audio,
            remembered_subtitle: self.saved_subtitle,
            remembered_languages: &self.saved_languages,
            continuation: crate::services::Continuation {
                binge_group: self
                    .binge_group
                    .as_deref(),
                info_hash: self
                    .season_release
                    .as_deref(),
            },
        }
    }
}

async fn items_playbackinfo_inner(
    state: AppState,
    session: auth::AuthSession,
    id: Uuid,
    mut q: api::PlaybackInfoQuery,
) -> Result<impl IntoResponse> {
    let (id, media_source_id) = StreamService::version_target(
        &state.ctx,
        Some(UserId(
            session
                .user
                .id,
        )),
        id,
        q.media_source_id,
    )
    .await;
    q.media_source_id = media_source_id;
    if let Some(running) = StreamService::running_release(
        &state.ctx,
        &session
            .device
            .id,
        id,
        q.media_source_id,
    ) {
        debug!(%running, "PlaybackInfo stays on the release being played");
        q.media_source_id = Some(running);
    }
    let media_source_id = q.media_source_id;

    trace!(?id, ?q, "items_playbackinfo");

    let reported_device_profile = q
        .device_profile
        .clone();

    if let Some(profile) = reported_device_profile.as_ref() {
        // Compare serialized rather than deriving PartialEq across the whole
        // DeviceProfile tree, and await the write (not fire-and-forget): a
        // client's very next request (e.g. an immediate subtitle fetch) reads
        // this profile back via `parsed_device_profile`, so it must be
        // committed before this response returns.
        let unchanged = session
            .device
            .parsed_device_profile()
            .and_then(|stored| serde_json::to_string(&stored).ok())
            == serde_json::to_string(profile).ok();
        if !unchanged {
            if let Err(err) = auth::Device::save_device_profile(
                &state
                    .ctx
                    .db,
                session
                    .user
                    .id,
                &session
                    .device
                    .id,
                profile,
            )
            .await
            {
                warn!(
                    "failed to persist device profile for {}: {err}",
                    session
                        .device
                        .id
                );
            }
        }
    }
    let device_profile = crate::jellyfin_client::merge_device_profile_subtitles(
        &session.device,
        reported_device_profile,
    );
    // Fall back to the last DeviceProfile this device sent for MediaSources
    // sorting only — transcode decisions above still use only what this
    // specific request sent, so a stale cached profile can't misroute a
    // direct-play/transcode choice.
    let sort_device_profile = device_profile
        .clone()
        .or_else(|| {
            crate::jellyfin_client::merge_device_profile_subtitles(
                &session.device,
                session
                    .device
                    .parsed_device_profile(),
            )
        });

    let probe_cfg = db::Settings::get_config_or_default(
        &state
            .ctx
            .db,
    )
    .await;
    let subtitle_dedup = SubtitleDedupSettings::from_config(&probe_cfg);
    let encoding_cfg = db::Settings::get_encoding_config(
        &state
            .ctx
            .db,
    )
    .await
    .unwrap_or_default();

    if session
        .user
        .policy
        .as_ref()
        .is_some_and(|p| !p.enable_media_playback)
    {
        return Err(anyhow::anyhow!("Forbidden")
            .context_forbidden("media playback is disabled"));
    }

    let media =
        MediaResolveService::resolve_item(media_source_id.unwrap_or(id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    // The source that will play must be allowed, and so must the title in the
    // URL when a MediaSourceId names something else (one of its streams).
    let title = match media_source_id {
        Some(source_id) if source_id != id => {
            MediaResolveService::resolve_item(id, &state.ctx).await?
        }
        _ => None,
    };
    for checked in std::iter::once(&media).chain(&title) {
        if checked
            .is_hidden_by_policy(
                &state
                    .ctx
                    .db,
                &session.user,
            )
            .await?
        {
            return Err(anyhow!("not found").context_not_found("not found"));
        }
    }

    // A series or season has no media of its own: Jellyfin answers with no
    // sources. Looking streams up by the series' id would ask addons for the
    // bare series IMDb id and can return episodes of another show (#892).
    // Clients play a series through its episodes (NextUp, then Episodes).
    if title.is_none()
        && matches!(media.kind, db::MediaKind::Series | db::MediaKind::Season)
    {
        return Ok(Json(api::PlaybackInfoResponse {
            media_sources: vec![no_streams_source(id)],
            play_session_id: Some(
                Uuid::new_v4()
                    .simple()
                    .to_string(),
            ),
            ..Default::default()
        }));
    }

    // A pinned or picked stream is a child of the channel: the channel decides.
    let is_live = media.is_live()
        || title
            .as_ref()
            .is_some_and(|item| item.is_live());

    // A live channel's source is often an addon relay URL. It may be a valid
    // HLS stream, but browsers cannot reliably open it directly: redirects,
    // CORS, and provider-specific request headers are outside their control.
    // Advertise server HLS from the outset instead of letting Jellyfin Web
    // attempt the raw source, fail visibly, then fall back to transcoding.
    if is_live {
        q.enable_direct_play = Some(false);
        q.enable_direct_stream = Some(false);
    }
    let is_track_item = media.is_track();
    let selected_source_language = media
        .inherited_original_language(
            &state
                .ctx
                .db,
        )
        .await
        .log_err("failed to load inherited original language")
        .ok()
        .flatten();

    let max_bitrate: Option<i64> = match (
        q.max_streaming_bitrate,
        device_profile
            .as_ref()
            .and_then(|p| p.max_streaming_bitrate),
    ) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };

    let play_session_id = common::get_uuid()
        .as_simple()
        .to_string();

    let subtitle_mode = encoding_cfg
        .subtitle_mode
        .unwrap_or_default();
    let cfg = PlaybackConfig {
        encoding_cfg,
        device_profile: device_profile.clone(),
        max_bitrate,
        play_session_id: play_session_id.clone(),
        item_id: id,
        subtitle_mode,
        is_live,
    };

    let playback_permissions =
        PlaybackPermissions::for_user(&cfg.encoding_cfg, Some(&session.user));

    // The user's sort mode, stream filter, preferences and remembered tracks,
    // shared with a download's selection.
    let selection = SourceSelection::load(
        &state.ctx,
        &session.user,
        id,
        selected_source_language.clone(),
        &probe_cfg,
        subtitle_mode,
        playback_permissions,
    )
    .await;
    let mut service = selection.service(&state.ctx, id, media_source_id);

    // Rank sources by how well they match the device's capabilities (transcode
    // cost, observed or explicitly supported 4K, HDR tier, bit depth, audio
    // quality, embedded subs) so the auto-play source is the best version.
    // The probe step orders candidates with it before probing, so the source
    // listed first is the one that gets a real probe. `None` keeps addon order.
    // Same combination as `max_bitrate` above, but derived from
    // `sort_device_profile` (fresh-with-persisted-fallback) so this ranking
    // pass's own bitrate cap is consistent with the resolution/codec
    // judgments it's already making from that same profile.
    // MaxStaticBitrate joins in here only: it picks the version, while
    // `max_bitrate` above stays what the client asked to transcode that
    // version to.
    let sort_max_bitrate: Option<i64> = [
        q.max_streaming_bitrate,
        sort_device_profile
            .as_ref()
            .and_then(|p| p.max_streaming_bitrate),
        sort_device_profile
            .as_ref()
            .and_then(|p| p.max_static_bitrate)
            .filter(|b| *b > 0),
    ]
    .into_iter()
    .flatten()
    .min();
    let ranking = selection.ranking(
        sort_device_profile.as_ref(),
        session
            .device
            .is_4k_capable
            == Some(true),
        q.subtitle_stream_index,
        sort_max_bitrate,
    );

    // Per-user playback preferences + remembered selections, resolved per source
    // via `MediaSourceInfo::resolve_default_streams` (see below). Ranking
    // resolves with the same inputs, so it judges each source by the tracks
    // this request will get.
    let ranking_prefs = selection.prefs(q.audio_stream_index, q.subtitle_stream_index);
    let user_cfg = &selection.user_cfg;
    let server_subtitle_lang = selection
        .server_metadata_language
        .as_deref();
    let (saved_audio, saved_subtitle) =
        (selection.saved_audio, selection.saved_subtitle);
    let saved_languages = &selection.saved_languages;

    let port = state
        .ctx
        .config
        .port;
    // When no explicit media_source_id was requested, `media` (just resolved
    // above) already IS the top-level item this branch would otherwise
    // re-fetch by `id` — clone it instead of a second identical DB round-trip.
    let subtitle_media_hint = media_source_id
        .is_none()
        .then(|| media.clone());
    // Addon subtitles are fetched per source inside `probe_candidates`,
    // alongside that source's probe, so only the item itself is loaded here.
    let (probed, subtitle_media) = tokio::join!(
        async {
            service
                .load(media, ranking, ranking_prefs)
                .await?;
            match service
                .probe_candidates(ranking, ranking_prefs)
                .await
            {
                Ok(probed) => Ok(probed),
                Err(err) if !is_live => {
                    warn!(%id, error = %err, "VOD stream probe failed; returning no-streams placeholder");
                    Ok(crate::services::stream_service::ProbedStreams {
                        results: Vec::new(),
                        specific_requested: false,
                    })
                }
                Err(err) => Err(err),
            }
        },
        async {
            // `id` is the top-level Movie/Episode UUID even when the request
            // targets a child source.
            match subtitle_media_hint {
                Some(hint) => Some(hint),
                None => db::Media::get_by_id(
                    &state
                        .ctx
                        .db,
                    &id,
                )
                .await
                .ok()
                .flatten(),
            }
        }
    );
    let probed = probed?;
    // The files next to the video, numbered as a block right after each
    // source's own streams, the same way the item lists them.
    let local_subtitles = match subtitle_media.clone() {
        Some(mut item) => {
            state
                .ctx
                .addons
                .fetch_local_subtitles(
                    &mut item,
                    &state.ctx,
                    Some(
                        session
                            .user
                            .id,
                    ),
                )
                .await
        }
        None => Vec::new(),
    };
    let item_runtime_seconds = subtitle_media
        .as_ref()
        .and_then(|item| item.runtime);
    // Without a media_source_id, `subtitle_media` is `media`, whose language
    // is already in `selected_source_language`.
    let item_language = match &subtitle_media {
        Some(item) if media_source_id.is_some() => item
            .inherited_original_language(
                &state
                    .ctx
                    .db,
            )
            .await
            .log_err("failed to load inherited original language")
            .ok()
            .flatten(),
        _ => None,
    };
    let original_language =
        playback_original_language(item_language, selected_source_language);
    let is_track = is_track_item
        || subtitle_media
            .as_ref()
            .is_some_and(|item| item.is_track());
    let has_lyrics = is_track;
    let specific_stream_requested = probed.specific_requested;
    let mut media_sources = Vec::with_capacity(
        probed
            .results
            .len(),
    );
    let mut source_extras: Vec<SourceExtras> = Vec::with_capacity(
        probed
            .results
            .len(),
    );

    for ProbeResult {
        mut source,
        stream,
        effective_stream,
        allow_subtitle_extraction,
        external_subtitles,
    } in probed.results
    {
        // Before any stream is dropped for the device, as the item does.
        let sidecar_start = sidecar_block_start(&source);
        // Metadata-only torrent probes may not know the container duration yet.
        // Keep the authoritative Movie/Episode duration in PlaybackInfo so
        // clients do not treat a normal VOD source as an indefinite stream.
        apply_item_runtime_fallback(&mut source, item_runtime_seconds);

        if has_lyrics {
            api::inject_lyric_stream(&mut source);
        }
        // Addon subtitles are numbered after every stream the probe found,
        // like Jellyfin's external ones, so none takes the number of an
        // embedded stream dropped for the device below.
        let first_free = first_free_index(&source);

        // Drop an embedded subtitle stream that can't be delivered any way we
        // support (see `subtitle_codec_deliverable`: deliverable via Embed,
        // or via External when extraction is feasible — only ever for a local
        // source; a remote one would mean ffmpeg reading the entire remote
        // file, so we never extract those). When not
        // deliverable, an image (PGS) subtitle can still be burned in
        // (subtitle_mode == Burn) — text subtitles have no burn-in path in
        // the transcode pipeline at all, so those (and everything else in
        // Strip mode) get dropped entirely, since there's truly nothing we
        // can do with them.
        // Must run before resolve_default_streams below, so a dropped stream
        // can never end up as the resolved default (a dangling index).
        source
            .media_streams
            .retain(|s| {
                crate::device_profile::keeps_embedded_subtitle(
                    s,
                    device_profile.as_ref(),
                    allow_subtitle_extraction,
                    subtitle_mode,
                )
            });

        // Independent of subtitle_mode: an embedded subtitle that won't be
        // Embed delivery anyway (slow on-demand HTTP extraction to serve it)
        // gets dropped when a confidently-matching addon external already
        // covers it — no reason to offer the slow path when a fast one
        // exists. Must also run before resolve_default_streams below.
        // Gated on the dedup setting: with it off, the user asked to see
        // every subtitle option, embedded ones included.
        if subtitle_dedup.enabled {
            drop_unsupported_embedded_subtitles_with_external_match(
                &mut source,
                &external_subtitles,
                device_profile.as_ref(),
            );
        }

        let external_subtitles = match sidecar_start {
            Some(start) => {
                let sidecars = local_sidecars(
                    &local_subtitles,
                    effective_stream
                        .stream_info
                        .as_ref()
                        .and_then(|info| {
                            info.filename
                                .as_deref()
                        }),
                );
                push_local_sidecars(
                    &mut source,
                    start,
                    &sidecars,
                    id,
                    session
                        .device
                        .access_token
                        .expose(),
                );
                without_sidecars(&external_subtitles, &sidecars)
            }
            None => external_subtitles,
        };

        // Resolve default audio/subtitle stream indexes for this source. These are
        // per-request API values (never persisted); resolving before the transcode
        // decision and subtitle delivery means those consumers see the stream the
        // client will actually get.
        source.resolve_default_streams_remembering(
            &user_cfg,
            server_subtitle_lang,
            original_language.as_deref(),
            q.audio_stream_index,
            q.subtitle_stream_index,
            saved_audio,
            saved_subtitle,
            &saved_languages,
        );
        let effective_sub_idx = q
            .subtitle_stream_index
            .or(source.default_subtitle_stream_index);

        // check_direct_play, the bitrate cap and the subtitle-burn check (in Burn
        // mode) all in one place — the same reasons construction ranking below
        // reuses for the persisted-profile fallback case.
        let mut transcode_reasons = crate::device_profile::compute_transcode_reasons(
            &source,
            device_profile.as_ref(),
            subtitle_mode,
            q.subtitle_stream_index,
            max_bitrate,
            allow_subtitle_extraction,
        );
        // RTSP streams can only be served via ffmpeg — never direct-playable.
        if matches!(
            stream
                .stream_info
                .as_ref()
                .map(|si| &si.descriptor),
            Some(crate::stream::StreamDescriptor::Rtsp { .. })
        ) {
            transcode_reasons.insert(api::TranscodeReason::ContainerNotSupported(
                "rtsp".to_string(),
            ));
        }
        // A live HLS playlist the client can't open itself is remuxed into
        // our own HLS. Proxied as is, its relative segment URLs would resolve
        // against our stream URL.
        if cfg.is_live
            && !source.is_passthrough()
            && source
                .container
                .as_ref()
                .is_some_and(|container| container.is_hls_input())
            && effective_stream
                .stream_info
                .as_ref()
                .and_then(|si| si.client_reachable_url())
                .is_none()
        {
            transcode_reasons.insert(api::TranscodeReason::ContainerNotSupported(
                "hls".to_string(),
            ));
        }

        debug!(
            stream_id = %stream.id,
            transcode_reasons = ?transcode_reasons,
            "playback decision"
        );

        // A playlist the client plays itself has nothing to transcode from:
        // ffmpeg can't read it either.
        let decision = if source.is_passthrough() {
            transcode_reasons = Default::default();
            TranscodeDecision::DirectPlay
        } else {
            build_transcode_decision(
                &source,
                &transcode_reasons,
                effective_sub_idx,
                &q,
                &session,
                &cfg,
                allow_subtitle_extraction,
            )
        };
        match decision {
            TranscodeDecision::DirectPlay => {
                // These are server capabilities, not the mode selected for this
                // request. Keep permitted processing available so the client can
                // re-request it later (for example, for subtitle burn-in).
                source.supports_transcoding =
                    playback_permissions.processing_available();
                source.supports_direct_play = true;
                // Jellyfin's direct stream is the unchanged file through the
                // server (`Static=true`), not a remux, so no processing
                // permission applies; Jellyfin keeps it equal to direct play.
                source.supports_direct_stream = true;
                source.transcoding_url = None;
                source.transcoding_container = None;
                if source.is_passthrough() {
                    source.supports_transcoding = false;
                }
            }
            TranscodeDecision::Transcode(outcome) => outcome.apply_to(&mut source),
        }

        let torrent = state
            .ctx
            .torrent
            .read()
            .await
            .clone();
        let mut sidecars = effective_stream
            .stream_info
            .as_ref()
            .and_then(|stream| {
                torrent
                    .as_ref()
                    .map(|mgr| stream.subtitle_sidecars(mgr))
            })
            .unwrap_or_default();
        // Subtitles the addon attached directly to this release (Stremio's
        // Stream.subtitles[], per-source — unlike the shared item-level
        // provider-addon list below). Folded into the same sidecar
        // mechanism as torrent-bundled subtitle files: both are subtitles
        // attached to this specific release rather than the item-level
        // provider-addon list, and the subtitle-download endpoint only
        // knows how to resolve a stream_index back to one of these via the
        // persisted sidecar route below — not via index arithmetic
        // reconstructed from a re-fetched addon list, which is what the
        // item-level `append_external_subtitles` call further down relies
        // on and which has no way to account for subtitles inserted here.
        // Surfacing these means a debrid/torrent release that already
        // bundles subs never needs on-demand embedded extraction at all.
        if let Some(stream_subs) = effective_stream
            .stream_info
            .as_ref()
            .filter(|si| {
                !si.subtitles
                    .is_empty()
            })
        {
            let converted: Vec<crate::addons::SubtitleInfo> = stream_subs
                .subtitles
                .iter()
                .map(crate::conversions::stremio_subtitle_to_subtitle_info)
                .collect();
            // Same language cap and embedded-overlap dedup the item-level
            // provider-addon list gets further down — an addon can attach
            // subtitles in dozens of languages, and without this every one
            // of them would land in the menu.
            let selected = filter_external_subtitles_for_source(
                &source,
                provider_filename(&source),
                &converted,
                &probe_cfg
                    .subtitle_languages
                    .clone()
                    .unwrap_or_default(),
                device_profile.as_ref(),
                subtitle_dedup,
            );
            sidecars.extend(
                selected
                    .into_iter()
                    .cloned(),
            );
        }
        let routes = inject_sidecar_subtitles(&mut source, sidecars);
        let subtitle_source_id = source.id;

        apply_subtitle_delivery(
            &mut source,
            id,
            session
                .device
                .access_token
                .expose(),
            &cfg.device_profile,
            cfg.subtitle_mode,
            allow_subtitle_extraction,
        );

        source.transcoding_reasons = transcode_reasons;

        // The subtitle the client will most likely request (the selected or
        // default one, when it's an embedded text track delivered externally).
        // Only started for the selected source, after ranking.
        let subtitle_prefetch = if allow_subtitle_extraction
            && let Some(index) = effective_sub_idx
            && let Some(delivery_format) = source
                .media_streams
                .iter()
                .find(|s| {
                    s.index == index
                        && s.type_ == api::MediaStreamType::Subtitle
                        && s.delivery_method
                            == Some(api::SubtitleDeliveryMethod::External)
                })
                .and_then(|s| {
                    s.delivery_url
                        .as_deref()
                })
                .and_then(|url| {
                    url.split('?')
                        .next()
                        .and_then(|path| {
                            path.rsplit('.')
                                .next()
                        })
                })
            && let Some(probe) = effective_stream
                .probe_data
                .clone()
            && probe
                .media_streams
                .iter()
                .any(|s| {
                    s.index == index
                        && s.type_ == api::MediaStreamType::Subtitle
                        && !s.is_external
                        && s.is_text_subtitle_stream()
                })
            && let Some(input_url) = effective_stream
                .stream_info
                .as_ref()
                .map(|si| {
                    si.descriptor
                        .server_input(effective_stream.id, port)
                }) {
            Some(SubtitlePrefetch {
                input_url,
                probe,
                media_source_id: subtitle_source_id,
                stream_index: index,
                delivery_format: delivery_format.to_string(),
            })
        } else {
            None
        };

        if device_profile.is_some()
            && probe_cfg
                .show_playback_decision_in_title
                .unwrap_or(true)
        {
            let source_bitrate = source.bitrate;
            let reasons = source
                .transcoding_reasons
                .clone();
            if let Some(video) = source
                .media_streams
                .iter_mut()
                .find(|s| matches!(s.type_, api::MediaStreamType::Video))
            {
                crate::device_profile::annotate_video_display_title(
                    video,
                    source_bitrate,
                    &reasons,
                );
            }
        }

        // Recompute from codec — never trust the stored DB value (may be stale).
        for s in &mut source.media_streams {
            if matches!(s.type_, api::MediaStreamType::Subtitle) {
                s.is_text_subtitle_stream = s.is_text_subtitle_stream();
            }
        }

        source_extras.push(SourceExtras {
            subtitle_routes: (subtitle_source_id, routes),
            external_subtitles,
            stream_id: stream.id,
            effective_stream_id: effective_stream.id,
            effective_release: Release::of(&effective_stream),
            first_free,
            subtitle_prefetch,
        });
        media_sources.push(source);
    }

    // Append only after the real stream indexes are known. Each source gets
    // the subtitles fetched for its own release.
    let subtitle_languages = probe_cfg
        .subtitle_languages
        .clone()
        .unwrap_or_default();
    for (source, extras) in media_sources
        .iter_mut()
        .zip(&source_extras)
    {
        append_external_subtitles(
            std::slice::from_mut(source),
            Some(extras.first_free),
            &extras.external_subtitles,
            &subtitle_languages,
            sort_device_profile.as_ref(),
            id,
            session
                .device
                .access_token
                .expose(),
            subtitle_dedup,
        );
    }

    // Re-resolve defaults after external subtitles were injected so language
    // matching can also pick addon subtitles (same request context as the
    // per-source resolve inside the probe loop).
    for source in &mut media_sources {
        source.resolve_default_streams_remembering(
            &user_cfg,
            server_subtitle_lang,
            original_language.as_deref(),
            q.audio_stream_index,
            q.subtitle_stream_index,
            saved_audio,
            saved_subtitle,
            &saved_languages,
        );
    }

    // Only the source that will actually play gets a background extraction.
    let selected_idx = if specific_stream_requested {
        q.media_source_id
            .and_then(|requested| {
                media_sources
                    .iter()
                    .position(|s| s.id == requested)
            })
            .unwrap_or(0)
    } else {
        0
    };
    if let Some(source) = media_sources.get(selected_idx) {
        StreamService::save_advertised_tracks(
            &state.ctx,
            &play_session_id,
            &source.media_streams,
        );
    }
    if let Some(extras) = source_extras.get(selected_idx) {
        service.save_selected_stream(
            &play_session_id,
            &session
                .device
                .id,
            specific_stream_requested,
            extras.stream_id,
            extras.effective_stream_id,
        );
        selection.remember_release(&state.ctx, &extras.effective_release);
    }
    if let Some(prefetch) = source_extras
        .get_mut(selected_idx)
        .and_then(|e| {
            e.subtitle_prefetch
                .take()
        })
    {
        crate::api::subtitles::prefetch_embedded_subtitles(
            state
                .ctx
                .config
                .data_dir
                .clone(),
            prefetch.input_url,
            prefetch.probe,
            id,
            prefetch.media_source_id,
            prefetch.stream_index,
            &prefetch.delivery_format,
        );
    }

    // Cache the group-resolved stream UUID so the stream endpoint can find it
    // without re-running filter_sources (which could pick a different candidate).
    service.save_preference(
        &session
            .device
            .id,
    );

    // When no specific stream was requested (initial load, or media_source_id == item_id),
    // override source[0].Id to equal the item ID — clients expect this for auto-play.
    // Group and specific-stream requests keep their own UUIDs (specific_stream_requested = true).
    let original_first_source_id = media_sources
        .first()
        .map(|source| source.id);
    if !specific_stream_requested && !media_sources.is_empty() {
        media_sources[0].id = id;
        media_sources[0].e_tag = id;
    }

    for (source, extras) in media_sources
        .iter()
        .zip(source_extras)
    {
        let (delivery_source_id, routes) = extras.subtitle_routes;
        // Subtitle URLs carry this id and no PlaySessionId, so the device's
        // selection must be findable under it, refreshed for this answer.
        StreamService::save_device_selection(
            &state.ctx,
            &session
                .device
                .id,
            id,
            delivery_source_id,
            extras.effective_stream_id,
        );
        // DeliveryUrl contains the source ID from apply_subtitle_delivery, while
        // some clients construct the route from the final MediaSourceInfo ID.
        // Cache both keys when auto-play rewrites the first source ID.
        if source.id != delivery_source_id {
            save_sidecar_subtitle_routes(
                &state.ctx,
                &session
                    .device
                    .id,
                id,
                source.id,
                routes.clone(),
            );
        }
        save_sidecar_subtitle_routes(
            &state.ctx,
            &session
                .device
                .id,
            id,
            delivery_source_id,
            routes,
        );
    }

    // Live TV: apply stream flags on top of whatever the probe/transcoding decided.
    if is_live {
        for source in &mut media_sources {
            source.is_infinite_stream = true;
            source.ignore_dts = true;
            source.ignore_index = true;
            source.read_at_native_framerate = true;
            source.buffer_ms = Some(1500);
            source.run_time_ticks = None;
            // Route through our proxy so clients don't hit the raw IPTV URL directly
            // (which may redirect and confuse players that don't follow 302 on streams).
            source.is_remote = false;
            // Swiftfin skips the video-stream URL path for live items and falls back to
            // path, which is now a fake strm path. Always provide a real transcode_url
            // so Swiftfin takes that branch instead.
            if source
                .transcoding_url
                .is_none()
            {
                source.transcoding_url = Some(format!(
                    "/videos/{}/stream?Static=true&PlaySessionId={}&MediaSourceId={}&ApiKey={}",
                    id,
                    play_session_id,
                    source.id,
                    session
                        .device
                        .access_token
                        .expose(),
                ));
            }
        }
    }

    let _error_code = if media_sources.is_empty() {
        media_sources.push(no_streams_source(id));
        Some(api::PlaybackErrorCode::NoCompatibleStream)
    } else {
        None
    };

    if session
        .device
        .is_4k_capable
        .is_none()
    {
        crate::services::four_k_capability::remember_sources(
            &state.ctx,
            session
                .user
                .id,
            &session
                .device
                .id,
            &play_session_id,
            &media_sources,
            original_first_source_id,
        );
    }

    let info = api::PlaybackInfoResponse {
        media_sources,
        play_session_id: Some(play_session_id),
        // error_code,
        ..Default::default()
    };

    trace!(?info, "items_playbackinfo_result");
    Ok(Json(info))
}

static NO_STREAMS_VIDEO: &[u8] = include_bytes!("../../assets/no-streams.mp4");

/// The placeholder source PlaybackInfo answers with when an item has nothing
/// to play: a short "no streams" clip, so the client shows something instead
/// of an endless spinner.
fn no_streams_source(id: Uuid) -> api::MediaSourceInfo {
    api::MediaSourceInfo {
        id,
        e_tag: id,
        name: Some("No streams found".to_string()),
        protocol: api::MediaProtocol::File,
        supports_direct_play: true,
        supports_direct_stream: true,
        supports_transcoding: true,
        path: Some("/videos/no-streams".to_string()),
        run_time_ticks: Some(10 * 3600 * 10_000_000),
        container: Some(VideoContainer::Mp4),
        bitrate: Some(100),
        size: Some(NO_STREAMS_VIDEO.len() as i64),
        formats: Some(vec![]),
        required_http_headers: Some(std::collections::HashMap::new()),
        media_streams: vec![api::MediaStream {
            type_: api::MediaStreamType::Video,
            codec: Some("h264".to_string()),
            is_default: true,
            index: 0,
            width: Some(640),
            height: Some(360),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn no_streams_response() -> http::Response<Body> {
    http::Response::builder()
        .header(http::header::CONTENT_TYPE, "video/mp4")
        .header(http::header::CONTENT_LENGTH, NO_STREAMS_VIDEO.len())
        .body(Body::from(NO_STREAMS_VIDEO))
        .unwrap()
}

/// What a request with no source to serve gets: a player plays the
/// placeholder clip, a download gets 503 with `Retry-After` so it tries again
/// later instead of keeping the clip as the file.
fn no_source_response(download: bool) -> axum::response::Response {
    if download {
        return (
            http::StatusCode::SERVICE_UNAVAILABLE,
            [(http::header::RETRY_AFTER, "60")],
            "no source is ready for download yet",
        )
            .into_response();
    }
    no_streams_response().into_response()
}

/// The release a download without a selected source serves: the one
/// PlaybackInfo would play first, ranked by the user's sort mode without a
/// device profile (a download is the file itself) and probed with the same
/// fallback. Kept as the device's pick, so range requests and resumes get the
/// same file without selecting again. Releases the debrid service doesn't
/// hold yet are left out: opening one adds it to the account and serves a
/// placeholder clip, which the download would save as the file.
async fn download_source(
    ctx: &crate::AppContext,
    id: Uuid,
    user: &db::User,
    device_key: Option<&str>,
) -> anyhow::Result<db::Media> {
    let media = MediaResolveService::resolve_item(id, ctx)
        .await?
        .ok_or_else(|| anyhow!("not found: {id}"))?;
    let pick_key = crate::store_keys::device_stream(
        id,
        &device_key
            .map(str::to_string)
            .unwrap_or_else(|| {
                user.id
                    .to_string()
            }),
    );
    if let Some(sid) = ctx
        .store
        .get::<Uuid>(&pick_key)
        .map(|sid| *sid)
        && let Some(source) = db::Media::get_by_id(&ctx.db, &sid)
            .await
            .ok()
            .flatten()
            .filter(|s| s.parent_id == Some(media.id) && !is_uncached_debrid(s))
    {
        return Ok(source);
    }

    let probe_cfg = db::Settings::get_config_or_default(&ctx.db).await;
    let encoding_cfg = db::Settings::get_encoding_config(&ctx.db)
        .await
        .unwrap_or_default();
    let item_language = media
        .inherited_original_language(&ctx.db)
        .await
        .ok()
        .flatten();
    let selection = SourceSelection::load(
        ctx,
        user,
        id,
        item_language,
        &probe_cfg,
        encoding_cfg
            .subtitle_mode
            .unwrap_or_default(),
        PlaybackPermissions::for_user(&encoding_cfg, Some(user)),
    )
    .await;
    let mut service = selection.service(ctx, id, None);
    // No device profile: a download is the file itself, served as is, so a
    // 4K file is not downscaled.
    let ranking = selection.ranking(None, true, None, None);
    let prefs = selection.prefs(None, None);
    service
        .load(media, ranking, prefs)
        .await?;
    // Also out of each group's fallback, so a failed probe never opens one.
    service.retain_streams(|s| !is_uncached_debrid(s));
    let source = service
        .probe_first(ranking, prefs)
        .await?
        .ok_or_else(|| anyhow!("no source is ready for download: {id}"))?;
    selection.remember_release(ctx, &Release::of(&source));
    ctx.store
        .save(
            pick_key,
            source.id,
            std::time::Duration::from_secs(24 * 3600),
        );
    Ok(source)
}

/// What a source continues from: the add-on's binge group and the torrent
/// it is a file of, where known.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Release {
    binge_group: Option<String>,
    info_hash: Option<String>,
}

impl Release {
    fn of(source: &db::Media) -> Self {
        let si = source
            .stream_info
            .as_ref();
        let non_empty = |value: Option<&String>| {
            value
                .filter(|value| !value.is_empty())
                .cloned()
        };
        Self {
            binge_group: non_empty(si.and_then(|si| {
                si.binge_group
                    .as_ref()
            })),
            info_hash: non_empty(si.and_then(|si| {
                si.torrent_info_hash
                    .as_ref()
            })),
        }
    }
}

/// A debrid release the service doesn't hold yet.
fn is_uncached_debrid(source: &db::Media) -> bool {
    source
        .stream_info
        .as_ref()
        .is_some_and(crate::stream::StreamInfo::is_uncached_debrid)
}

#[get("/videos/no-streams")]
pub async fn videos_no_streams() -> impl IntoResponse {
    no_streams_response()
}

/// `filename` with its extension replaced by `ext` (or appended when it has none).
fn with_extension(filename: String, ext: &str) -> String {
    match filename.rfind('.') {
        Some(dot) if dot > 0 && !filename[..dot].contains(['/', '\\']) => {
            format!("{}.{}", &filename[..dot], ext)
        }
        _ => format!("{filename}.{ext}"),
    }
}

/// Outcome of a download spool job, shared with the readers tailing
/// it: `None` while it runs, then the result. Carrying the outcome —
/// not a bare done bool — is what lets a reader tell a finished file
/// from a truncating failure (see `tail_download_stream`).
type SpoolOutcome = Option<std::result::Result<(), String>>;

/// In-flight download spools by cache key: the temp file being written and
/// a flag flipped when the job finishes (renamed into place on success,
/// removed on failure). Readers tail the temp file while it fills.
static DOWNLOAD_SPOOLS: std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<
            String,
            (std::path::PathBuf, tokio::sync::watch::Sender<SpoolOutcome>),
        >,
    >,
> = std::sync::OnceLock::new();

fn download_spools() -> &'static std::sync::Mutex<
    std::collections::HashMap<
        String,
        (std::path::PathBuf, tokio::sync::watch::Sender<SpoolOutcome>),
    >,
> {
    DOWNLOAD_SPOOLS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Removes a spool's registry entry when the job task ends, however it
/// ends, and reports failure if the job died before reporting its own
/// outcome (panic, cancellation): without it a dead job would leave a
/// flag that never flips and tailing readers hanging forever.
struct SpoolGuard {
    key: String,
    tx: tokio::sync::watch::Sender<SpoolOutcome>,
    reported: bool,
}

impl SpoolGuard {
    fn finish(&mut self, outcome: std::result::Result<(), String>) {
        let _ = self
            .tx
            .send(Some(outcome));
        self.reported = true;
    }
}

impl Drop for SpoolGuard {
    fn drop(&mut self) {
        if !self.reported {
            let _ = self
                .tx
                .send(Some(Err(
                    "download spool ended without a result".to_string()
                )));
        }
        // Cleanup must not panic: a poisoned lock here would abort the
        // unwind and leave the entry behind.
        download_spools()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
    }
}

/// What serving a download found for its cache key.
enum SpoolReady {
    /// A completed spool is already on disk: serve it directly.
    Completed,
    /// A spool job is writing this temp file; tail it until the
    /// outcome flips.
    Running(
        std::path::PathBuf,
        tokio::sync::watch::Receiver<SpoolOutcome>,
    ),
}

/// Start (or join) the spool job for a download cache key, returning
/// how to serve it. The completed-file re-check and the spawn happen
/// under the registry lock, so two requests racing the finish of a
/// job cannot both conclude there is nothing to serve and start
/// duplicate spools; spawning FFmpeg synchronously also lets a spawn
/// failure fail the request (5xx) instead of answering 200 and then
/// streaming an empty body.
fn ensure_download_spool(
    key: String,
    params: crate::playback::engine::ProgressiveTranscodeParams,
    temp_path: std::path::PathBuf,
    final_path: std::path::PathBuf,
    expected_secs: Option<f64>,
    progress: Option<std::sync::Arc<crate::playback_session::ProgressiveProgress>>,
) -> Result<SpoolReady> {
    let (tx, rx) = tokio::sync::watch::channel(None);
    {
        let mut spools = download_spools()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if std::fs::metadata(&final_path)
            .map(|m| m.len())
            .unwrap_or(0)
            > 0
        {
            return Ok(SpoolReady::Completed);
        }
        if let Some((running_path, running_tx)) = spools.get(&key) {
            return Ok(SpoolReady::Running(
                running_path.clone(),
                running_tx.subscribe(),
            ));
        }
        spools.insert(key.clone(), (temp_path.clone(), tx.clone()));
        // Synchronous spawn under the lock (a process spawn, no await):
        // the entry above already makes this job the one spool for the
        // key, and a failure removes it again before propagating.
        let child = match crate::playback::engine::spawn_progressive_spool(
            params, &temp_path, progress,
        ) {
            Ok(child) => child,
            Err(e) => {
                spools.remove(&key);
                return Err(e.into());
            }
        };
        let job_temp_path = temp_path.clone();
        let job_final_path = final_path.clone();
        let job_key = key.clone();
        tokio::spawn(async move {
            let mut guard = SpoolGuard {
                key: job_key,
                tx: tx.clone(),
                reported: false,
            };
            let outcome = crate::playback::engine::wait_progressive_spool(
                child,
                &job_temp_path,
                expected_secs,
            )
            .await
            .map_err(|e| format!("{e:#}"));
            // Publish before reporting: a reader that sees success
            // must find the finished file already in place, and a
            // reader that sees failure must not be handed it. (On
            // failure the wait has already removed the temp file.)
            let outcome = match outcome {
                Ok(()) => {
                    match tokio::fs::rename(&job_temp_path, &job_final_path).await {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            warn!("download spool rename failed: {e}");
                            let _ = tokio::fs::remove_file(&job_temp_path).await;
                            Err(format!("download spool rename failed: {e}"))
                        }
                    }
                }
                Err(message) => {
                    warn!("download spool failed: {message}");
                    Err(message)
                }
            };
            guard.finish(outcome);
        });
    }
    Ok(SpoolReady::Running(temp_path, rx))
}

/// Stream a spool temp file from the start while the job writes it,
/// ending at the job's outcome, or at the finished file if the rename
/// beat the reader's open. A failed job ends the stream with an error
/// instead of a clean EOF, so hyper aborts the chunked response and
/// the client does not save the partial file as a complete download.
///
/// No Range is honoured here: while the file is still growing its
/// length is unknown, so a range response could not be made
/// spec-valid (a satisfiable `Content-Range` needs the total, suffix
/// ranges need the end, and a start past the eventual EOF is a 416,
/// not an empty 206). A download still spooling answers 200 from byte
/// 0 without `Accept-Ranges`; resumable ranges come from the
/// completed file through the local-file path, which resolves them
/// properly.
fn tail_download_stream(
    path: std::path::PathBuf,
    fallback: Option<std::path::PathBuf>,
    done: tokio::sync::watch::Receiver<SpoolOutcome>,
) -> impl futures::Stream<Item = std::result::Result<bytes::Bytes, std::io::Error>> + Send
{
    struct TailState {
        path: std::path::PathBuf,
        fallback: Option<std::path::PathBuf>,
        file: Option<tokio::fs::File>,
        failure: Option<String>,
        reported_failure: bool,
        terminated: bool,
        /// Reused between reads: a download is many 256 KiB chunks, and a
        /// fresh Vec per chunk means allocating, zeroing and copying each.
        buf: bytes::BytesMut,
        done: tokio::sync::watch::Receiver<SpoolOutcome>,
    }
    futures::stream::unfold(
        TailState {
            path,
            fallback,
            file: None,
            failure: None,
            reported_failure: false,
            terminated: false,
            buf: bytes::BytesMut::new(),
            done,
        },
        |mut st| async move {
            use tokio::io::AsyncReadExt;
            loop {
                if st.terminated {
                    return None;
                }
                let outcome: SpoolOutcome = (*st
                    .done
                    .borrow())
                .clone();
                if let Some(Err(message)) = &outcome
                    && st
                        .failure
                        .is_none()
                {
                    st.failure = Some(message.clone());
                }
                if st
                    .file
                    .is_none()
                {
                    match tokio::fs::File::open(&st.path).await {
                        Ok(f) => st.file = Some(f),
                        Err(_) if outcome.is_none() => {
                            tokio::time::sleep(std::time::Duration::from_millis(100))
                                .await;
                            continue;
                        }
                        Err(_) => match st
                            .fallback
                            .take()
                        {
                            Some(final_path) => {
                                st.path = final_path;
                                continue;
                            }
                            None => {
                                // The job is over and neither file is
                                // there to read: report the failure
                                // once instead of an empty clean EOF.
                                if st
                                    .failure
                                    .is_some()
                                    && !st.reported_failure
                                {
                                    st.reported_failure = true;
                                    st.terminated = true;
                                    return Some((
                                        Err(std::io::Error::other(
                                            st.failure
                                                .take()
                                                .unwrap(),
                                        )),
                                        st,
                                    ));
                                }
                                if st
                                    .failure
                                    .is_none()
                                    && matches!(outcome, Some(Ok(())))
                                {
                                    // The job says the download is
                                    // complete but its file cannot be
                                    // read: an error, not a clean EOF
                                    // a client would save as the file.
                                    st.terminated = true;
                                    return Some((
                                        Err(std::io::Error::other(
                                            "download finished but its spool file is missing",
                                        )),
                                        st,
                                    ));
                                }
                                return None;
                            }
                        },
                    }
                }
                st.buf
                    .reserve(256 * 1024);
                match st
                    .file
                    .as_mut()
                    .unwrap()
                    .read_buf(&mut st.buf)
                    .await
                {
                    Ok(0) => {
                        if outcome.is_some() {
                            if st
                                .failure
                                .is_some()
                                && !st.reported_failure
                            {
                                st.reported_failure = true;
                                return Some((
                                    Err(std::io::Error::other(
                                        st.failure
                                            .take()
                                            .unwrap(),
                                    )),
                                    st,
                                ));
                            }
                            return None;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    Ok(n) => {
                        return Some((
                            Ok(st
                                .buf
                                .split_to(n)
                                .freeze()),
                            st,
                        ));
                    }
                    Err(e) => {
                        st.terminated = true;
                        return Some((Err(e), st));
                    }
                }
            }
        },
    )
}

/// Serve a completed spool file directly: the local-file source
/// resolves the request's Range (suffix ranges, clamping, 416) against
/// the known size and answers with `Content-Length`.
async fn serve_completed_download(
    state: &AppState,
    headers: &headers::HeaderMap,
    final_path: &std::path::Path,
) -> Result<axum::response::Response> {
    let resp = crate::stream::StreamDescriptor::Local(final_path.to_path_buf())
        .into_source()
        .serve(state, headers)
        .await?;
    Ok(resp.into_response())
}

/// Remove spool temp files a crashed process left behind. Runs once
/// per process, at the first download — before that download's spool
/// starts, so it can never delete a temp file this process is
/// writing. Completed downloads (`<key>.<ext>`, no `.part-` in the
/// name) are kept indefinitely; bounding their growth needs an
/// eviction policy, which is a follow-up rather than something to
/// invent here, but it means the downloads directory grows with
/// every distinct download.
fn sweep_download_spools(dir: &std::path::Path) {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .contains(".part-")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    });
}

/// Name of the download spool directory under the transcode scratch dir.
/// `CleanTranscodeFolderTask` sweeps every other entry there as an orphaned
/// session, so it has to know this one by name.
pub(crate) const DOWNLOAD_SPOOL_DIR: &str = "downloads";

/// Directory holding spooled download files: a `downloads` subdir of
/// the established transcode scratch dir (`resolve_transcode_dir` —
/// `<data_dir>/transcode_sessions` when writable, else the temp-dir
/// fallback), so the writability probe and fallback selection are
/// reused instead of paralleled. The subdir is separate from the
/// per-session output dirs, and session cleanup (`kill_transcode`)
/// only removes an individual session's output dir, so the cache
/// survives it. The inherited trade-off: when the temp fallback is
/// in play the cache is ephemeral across restarts — the same
/// semantics transcode sessions themselves accept.
fn downloads_dir(state: &AppState) -> std::path::PathBuf {
    crate::resolve_transcode_dir(
        &state
            .ctx
            .config
            .data_dir,
    )
    .join(DOWNLOAD_SPOOL_DIR)
}

/// Best-effort byte size of a progressive output: its run time times the
/// summed bitrates of the streams it carries. Only ever a hint (see
/// `download_estimate_headers`) - FFmpeg's real output size is known only
/// once it has finished writing.
fn estimated_download_size(
    duration_ticks: Option<i64>,
    bitrate_bps: u64,
) -> Option<u64> {
    let secs = duration_ticks
        .filter(|ticks| *ticks > 0)
        .map(|ticks| ticks as f64 / 10_000_000.0)?;
    (bitrate_bps > 0).then(|| (secs * bitrate_bps as f64 / 8.0).round() as u64)
}

/// Informational headers for a download whose final size is not known yet.
/// They are hints for a client that wants to show a size or a percentage;
/// the response itself stays chunked, because a guessed `Content-Length`
/// that is off by a byte either truncates the file or leaves the client
/// waiting for bytes that never come.
fn download_estimate_headers(
    duration_ticks: Option<i64>,
    estimated_size: Option<u64>,
) -> Vec<(&'static str, String)> {
    let mut headers = Vec::new();
    if let Some(secs) = duration_ticks
        .filter(|ticks| *ticks > 0)
        .map(|ticks| ticks as f64 / 10_000_000.0)
    {
        headers.push(("X-Content-Duration", format!("{secs:.3}")));
    }
    if let Some(size) = estimated_size.filter(|size| *size > 0) {
        headers.push(("X-Remux-Estimated-Size", size.to_string()));
    }
    headers
}

/// Start offset of a simple `Range: bytes=N-` request, if it names one.
/// Suffix, multi-range and unparsable forms return `None` and are treated
/// like no range: while a spool fills there is nothing spec-valid to answer
/// them with, and the completed file resolves them properly afterwards.
fn range_start_offset(headers: &headers::HeaderMap) -> Option<u64> {
    let value = headers
        .get(http::header::RANGE)?
        .to_str()
        .ok()?;
    let (start, _) = value
        .strip_prefix("bytes=")?
        .split_once('-')?;
    start
        .trim()
        .parse()
        .ok()
}

/// Serve an HLS download from its spooled cache file: directly with
/// Range/Content-Length once complete, or by tailing the temp file
/// while the spool job is still writing it.
async fn serve_spooled_download(
    state: &AppState,
    headers: &headers::HeaderMap,
    params: crate::playback::engine::ProgressiveTranscodeParams,
    format: &crate::playback::engine::ProgressiveFormat,
    expected_secs: Option<f64>,
    progress: Option<std::sync::Arc<crate::playback_session::ProgressiveProgress>>,
) -> Result<axum::response::Response> {
    // The exact size is only known once FFmpeg has written the spool, so a
    // still-filling download carries an estimate instead; `params` is moved
    // into the spool job below, hence taken here. A seek serves only the rest
    // of the item, and the DURATION declaration nets the seek out too.
    let remaining_ticks = params
        .duration_ticks
        .map(|ticks| {
            ticks.saturating_sub(
                params
                    .start_time_ticks
                    .unwrap_or(0),
            )
        });
    let bitrate_bps = params
        .video_bitrate
        .unwrap_or(0) as u64
        + params
            .audio_bitrate
            .unwrap_or(0) as u64;
    let estimate_headers = download_estimate_headers(
        remaining_ticks,
        estimated_download_size(remaining_ticks, bitrate_bps),
    );
    let ext = format.extension();
    let dir = downloads_dir(state);
    tokio::fs::create_dir_all(&dir).await?;
    sweep_download_spools(&dir);
    // The key is a hash of the FFmpeg arguments that produce the
    // bytes (`progressive_output_key`), so two requests spool-serve
    // from the same file exactly when they would transcode to the
    // same output.
    let key = crate::playback::engine::progressive_output_key(&params);
    let final_path = dir.join(format!("{key}.{ext}"));
    if std::fs::metadata(&final_path)
        .map(|m| m.len())
        .unwrap_or(0)
        > 0
    {
        return serve_completed_download(state, headers, &final_path).await;
    }
    let temp_path = dir.join(format!("{key}.{ext}.part-{}", uuid::Uuid::new_v4()));
    let (running_path, mut done_rx) = match ensure_download_spool(
        key,
        params,
        temp_path,
        final_path.clone(),
        expected_secs,
        progress,
    )? {
        SpoolReady::Completed => {
            return serve_completed_download(state, headers, &final_path).await;
        }
        SpoolReady::Running(path, rx) => (path, rx),
    };
    // A range can only be resolved against a file of known length. While the
    // spool fills, a start offset is waited out (the job is already running
    // and normally finishes in well under a minute) and then served from the
    // completed file; answering 200 from byte 0 instead would corrupt a
    // client that appends the body to its partial file.
    if range_start_offset(headers).is_some_and(|start| start > 0) {
        while done_rx
            .borrow()
            .is_none()
        {
            if done_rx
                .changed()
                .await
                .is_err()
            {
                break;
            }
        }
        let finished = matches!(&*done_rx.borrow(), Some(Ok(())))
            && std::fs::metadata(&final_path)
                .map(|m| m.len())
                .unwrap_or(0)
                > 0;
        return if finished {
            serve_completed_download(state, headers, &final_path).await
        } else {
            Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                [(http::header::RETRY_AFTER, "10")],
                "download is still being prepared",
            )
                .into_response())
        };
    }
    let stream = tail_download_stream(running_path, Some(final_path.clone()), done_rx);
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", crate::stream::mime_from_path(&final_path))
        .header("Cache-Control", "no-cache, no-store");
    for (name, value) in estimate_headers {
        response = response.header(name, value);
    }
    Ok(response
        .body(Body::from_stream(stream))
        .unwrap())
}

/// Starts a direct playback for the given media UUID.
///
/// # Range
///
/// The `Range` header is forwarded to the upstream server. If no `Range` is provided,
/// the full video is sent.
///
#[get("/items/{id}/file", "/items/{id}/download")]
pub async fn items_file(
    headers: headers::HeaderMap,
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(mut q): Query<api::VideoStreamQuery>,
) -> Result<impl IntoResponse> {
    q.static_ = Some(true);
    // A download is saved by the client as a media file, so an HLS source must
    // not be served statically: that hands back a playlist, which the client
    // stores under a media filename as unplayable text. Default to a copy-codec
    // Matroska remux instead; `videos_stream_inner` takes the progressive path
    // for HLS sources on a download and keeps serving file sources directly.
    if q.container
        .is_none()
    {
        q.container = Some("mkv".to_string());
    }
    if q.video_codec
        .is_none()
    {
        q.video_codec = Some("copy".to_string());
    }
    if q.audio_codec
        .is_none()
    {
        q.audio_codec = Some("copy".to_string());
    }
    // What an HLS download's bytes will be: the requested container,
    // with the engine's copy-into-MP4-promoted-to-Matroska rule — the
    // filename must name the bytes served, not the `.m3u8` source.
    let hls_download_ext = crate::playback::engine::ProgressiveFormat::for_request(
        q.container
            .as_deref()
            .unwrap_or("mkv"),
        q.video_codec
            .as_deref()
            .is_some_and(|codec| codec.eq_ignore_ascii_case("copy")),
    )
    .extension()
    .to_string();
    let filename = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await
    .ok()
    .flatten()
    .map(|m| {
        let is_hls = m.probes_as_hls();
        let filename = m
            .stream_info
            .and_then(|si| si.filename)
            .unwrap_or_else(|| format!("{}.mkv", m.title));
        // An HLS download is served remuxed (see `items_file` above),
        // whatever the source filename calls it — `.m3u8` would name
        // the playlist we are deliberately not serving.
        if is_hls {
            with_extension(filename, &hls_download_ext)
        } else {
            filename
        }
    })
    .unwrap_or_else(|| "download.mkv".to_string());
    let safe = filename
        .replace('"', "")
        .replace('\\', "");
    let mut response = videos_stream_inner(
        headers,
        state,
        Some(
            session
                .user
                .id,
        ),
        Some(
            session
                .device
                .id
                .clone(),
        ),
        id,
        q,
        true,
    )
    .await?
    .into_response();
    if let Ok(val) =
        http::HeaderValue::from_str(&format!("attachment; filename=\"{}\"", safe))
    {
        response
            .headers_mut()
            .insert(http::header::CONTENT_DISPOSITION, val);
    }
    Ok(response)
}

/// These routes have no session extractor — clients like Infuse hit them
/// without a `PlaySessionId`/`DeviceId`, and must still work with no token at
/// all. Resolve the caller's user and device best-effort from whatever
/// `ApiKey`/`Token` is present (never rejecting the request) so per-device
/// cache scoping (e.g. `device_selected_stream_for`) still works when a valid
/// token happens to be there. An API key resolves to the same synthetic
/// `apikey-<token>` device `AuthSession` gives it, so a session-less stream
/// request finds the selection PlaybackInfo saved under that device.
async fn best_effort_caller(
    state: &AppState,
    jfauth: &auth::JellyfinAuthHeader,
) -> (Option<Uuid>, Option<String>) {
    let db = &state
        .ctx
        .db;
    let Some(token) = jfauth
        .token
        .as_deref()
    else {
        return (None, None);
    };
    if let Ok(Some(device)) = auth::Device::get_by_access_token(db, token).await {
        return (Some(device.user_id), Some(device.id));
    }
    // Mirrors `AuthSession`'s API-key fallback: admin user, synthetic device.
    if !matches!(
        crate::db::ApiKey::get_by_token(db, token).await,
        Ok(Some(_))
    ) {
        return (None, None);
    }
    let admin_id = sqlx::query_as::<_, crate::db::User>(
        "SELECT * FROM users WHERE is_admin = 1 LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .map(|u| u.id);
    (admin_id, Some(format!("apikey-{token}")))
}

/// # Static
///
/// If the `static_` query parameter is set to `true`, the response will be a static
/// video stream. Otherwise, a progressive transcode is started.
#[get("/audio/{id}/stream")]
pub async fn audio_stream(
    headers: headers::HeaderMap,
    State(state): State<AppState>,
    jfauth: auth::JellyfinAuthHeader,
    Path(id): Path<Uuid>,
    Query(q): Query<api::VideoStreamQuery>,
) -> Result<impl IntoResponse> {
    let (user_id, device_id) = best_effort_caller(&state, &jfauth).await;
    videos_stream_inner(headers, state, user_id, device_id, id, q, false).await
}

#[get("/audio/{id}/stream.{container}")]
pub async fn audio_stream_by_container(
    headers: headers::HeaderMap,
    State(state): State<AppState>,
    jfauth: auth::JellyfinAuthHeader,
    Path((id, container)): Path<(Uuid, String)>,
    Query(mut q): Query<api::VideoStreamQuery>,
) -> Result<impl IntoResponse> {
    if q.container
        .is_none()
    {
        q.container = Some(container);
    }
    let (user_id, device_id) = best_effort_caller(&state, &jfauth).await;
    videos_stream_inner(headers, state, user_id, device_id, id, q, false).await
}

#[get("/videos/{id}/stream")]
pub async fn videos_stream(
    headers: headers::HeaderMap,
    State(state): State<AppState>,
    jfauth: auth::JellyfinAuthHeader,
    Path(id): Path<Uuid>,
    Query(q): Query<api::VideoStreamQuery>,
) -> Result<impl IntoResponse> {
    let (user_id, device_id) = best_effort_caller(&state, &jfauth).await;
    videos_stream_inner(headers, state, user_id, device_id, id, q, false).await
}

#[get("/videos/{id}/stream.{container}")]
pub async fn videos_stream_by_container(
    headers: headers::HeaderMap,
    State(state): State<AppState>,
    jfauth: auth::JellyfinAuthHeader,
    Path((id, container)): Path<(Uuid, String)>,
    Query(mut q): Query<api::VideoStreamQuery>,
) -> Result<impl IntoResponse> {
    if q.container
        .is_none()
    {
        q.container = Some(container);
    }
    let (user_id, device_id) = best_effort_caller(&state, &jfauth).await;
    videos_stream_inner(headers, state, user_id, device_id, id, q, false).await
}

/// A Matroska source can be served unchanged when the requested output is
/// Matroska. `stream.mkv` callers commonly omit `AudioCodec`; unlike the
/// progressive endpoint's FFmpeg default, that does not itself request an
/// audio conversion.
fn can_serve_mkv_source_directly(
    container: &str,
    audio_codec: Option<&str>,
    has_audio_options: bool,
) -> bool {
    if has_audio_options {
        return false;
    }

    let audio_is_copy_or_unspecified = audio_codec
        .map(|codec| codec.eq_ignore_ascii_case("copy"))
        .unwrap_or(true);

    match container
        .to_ascii_lowercase()
        .as_str()
    {
        // `build_progressive_args` promotes copy/copy MP4 output to Matroska,
        // so this is also an unchanged source response.
        "mp4" => audio_codec
            .map(|codec| codec.eq_ignore_ascii_case("copy"))
            .unwrap_or(false),
        "mkv" | "matroska" => audio_is_copy_or_unspecified,
        _ => false,
    }
}

/// Compute aspect-preserving, even output dimensions for a progressive stream.
/// When video is stream-copied (or no downscale cap applies), returns the source dimensions.
fn progressive_output_dimensions(
    src_w: Option<i64>,
    src_h: Option<i64>,
    max_w: Option<i64>,
    max_h: Option<i64>,
    is_copy_video: bool,
) -> (Option<i32>, Option<i32>) {
    if is_copy_video {
        return (src_w.map(|v| v as i32), src_h.map(|v| v as i32));
    }
    let (Some(sw), Some(sh)) = (src_w, src_h) else {
        return (src_w.map(|v| v as i32), src_h.map(|v| v as i32));
    };
    if sw <= 0 || sh <= 0 {
        return (Some(sw as i32), Some(sh as i32));
    }
    let mut scale = 1.0_f64;
    if let Some(mw) = max_w.filter(|&v| v > 0) {
        scale = scale.min(mw as f64 / sw as f64);
    }
    if let Some(mh) = max_h.filter(|&v| v > 0) {
        scale = scale.min(mh as f64 / sh as f64);
    }
    if scale >= 1.0 {
        return (Some(sw as i32), Some(sh as i32));
    }
    let out_w = (((sw as f64 * scale).round() as i64) & !1).max(2) as i32;
    let out_h = (((sh as f64 * scale).round() as i64) & !1).max(2) as i32;
    (Some(out_w), Some(out_h))
}

async fn videos_stream_inner(
    headers: headers::HeaderMap,
    state: AppState,
    user_id: Option<Uuid>,
    device_id: Option<String>,
    id: Uuid,
    q: api::VideoStreamQuery,
    download: bool,
) -> Result<impl IntoResponse> {
    let user = if let Some(user_id) = user_id {
        db::User::get_by_id(
            &state
                .ctx
                .db,
            &user_id,
        )
        .await?
    } else {
        None
    };

    // Follow the stream PlaybackInfo selected. A client may echo the item
    // ID, group ID, or original stream ID even after probe fallback;
    // resolving that ID directly would serve a different stream than the
    // one whose media info the client was given.
    // A version held as the item id maps back to its owner first, so the saved
    // selection is looked up under the same key PlaybackInfo stored it with.
    let (id, media_source_id) = StreamService::version_target(
        &state.ctx,
        user_id.map(UserId),
        id,
        q.media_source_id,
    )
    .await;
    let selected = StreamService::selected_stream_id(
        &state.ctx,
        device_id.as_deref(),
        id,
        media_source_id,
        q.play_session_id
            .as_deref(),
    );
    let requested_id = selected.or(media_source_id);
    let device_key = q
        .device_id
        .as_deref();
    // A download without a selected source serves what PlaybackInfo would
    // play first.
    let media = match (download, requested_id, user.as_ref()) {
        (true, None, Some(user)) => {
            download_source(&state.ctx, id, user, device_key.or(device_id.as_deref()))
                .await
        }
        _ => {
            StreamService::lookup(&state.ctx, id, requested_id, device_key, user_id)
                .await
        }
    };

    // Both fallthroughs serve the no-streams placeholder with HTTP 200 (the
    // client plays a blank clip), or a retryable error to a download, which
    // would save the clip as the file. Log why, or the failure is invisible.
    let media = match media {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                item = %id,
                media_source = ?q.media_source_id,
                download,
                "stream lookup failed; serving no source: {e:#}"
            );
            return Ok(no_source_response(download));
        }
    };
    // Refuse streams of a title the user's policy hides. A request without a
    // token has no known user, so there is nothing to check it against.
    if let Some(user) = &user {
        if media
            .is_hidden_by_policy(
                &state
                    .ctx
                    .db,
                user,
            )
            .await?
        {
            return Err(anyhow!("not found").context_not_found("not found"));
        }
    }
    let Some(si) = media
        .stream_info
        .clone()
    else {
        tracing::warn!(
            item = %id,
            media = %media.id,
            download,
            "resolved media has no stream_info; serving no source"
        );
        return Ok(no_source_response(download));
    };
    let descriptor = si
        .descriptor
        .clone();
    let encoding_opts = crate::db::Settings::get_encoding_config(
        &state
            .ctx
            .db,
    )
    .await
    .unwrap_or_default();
    let permissions = PlaybackPermissions::for_user(&encoding_opts, user.as_ref());
    let requested_video_codec = q
        .video_codec
        .as_deref()
        .unwrap_or("copy");
    let requested_audio_codec = q
        .audio_codec
        .clone();
    let burn_subtitle_requested = crate::api::hls::burn_subtitle_requested(
        requested_video_codec,
        q.subtitle_method
            .as_deref()
            == Some("Encode")
            && q.subtitle_stream_index
                .is_some_and(|index| index >= 0),
    );
    let source_audio = media
        .probe_data
        .as_ref()
        .and_then(|p| selected_audio_stream(p, q.audio_stream_index));
    let requested_audio = requested_audio_codec
        .as_deref()
        .unwrap_or("aac");
    let audio_passthrough = audio_is_passthrough(
        requested_audio,
        source_audio
            .as_ref()
            .and_then(|s| {
                s.codec
                    .as_deref()
            }),
        source_audio
            .as_ref()
            .and_then(|s| s.channels),
        source_audio
            .as_ref()
            .and_then(|s| s.bit_rate),
        q.audio_channels
            .or(q.max_audio_channels)
            .or(q.transcoding_max_audio_channels),
        q.audio_bit_rate,
    );
    let resolved_codecs = permissions.resolve_codecs(
        requested_video_codec,
        requested_audio,
        audio_passthrough,
        burn_subtitle_requested,
    );
    let playback_id = q
        .play_session_id
        .clone()
        .or_else(|| {
            state
                .ctx
                .sessions
                .get_by_device(
                    q.device_id
                        .as_deref()
                        .or(device_id.as_deref())?,
                )
                .filter(|session| session.item_id == id)
                .map(|session| session.play_session_id)
        });
    if let (Some(psid), crate::stream::StreamDescriptor::Torrent { info_hash, .. }) =
        (playback_id.as_deref(), &descriptor)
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
                .retain_torrent(psid, &torrent, info_hash)
                .await;
        }
    }

    // Record what this endpoint actually serves; the client's report may differ.
    let sessions = state
        .ctx
        .sessions
        .clone();
    let record_served = |served: ServedPlayback| {
        if let Some(playback_id) = playback_id.as_deref() {
            sessions.record_server_play_method(playback_id, served);
        }
    };

    // Direct play: serve bytes directly through the StreamSource trait.
    // This handles HTTP, local files, torrents, and opendal without going through
    // our own HTTP proxy — TorrentSource resolves and streams inline.
    // A download of an HLS source must not take this branch: it would serve the
    // playlist itself (see `items_file`), which the client saves as the media
    // file. Fall through to the progressive remux below, which produces a
    // single Matroska file from the segments. The fall-through only applies
    // where codec resolution sanctions FFmpeg: with remuxing disabled,
    // `direct_play_only` keeps an HLS download on today's static behaviour
    // instead of starting FFmpeg against the permission.
    if (q
        .static_
        .unwrap_or(false)
        || resolved_codecs.direct_play_only)
        && !(download && media.probes_as_hls() && !resolved_codecs.direct_play_only)
    {
        record_served(ServedPlayback::Direct);
        // A live HLS playlist is only played statically when the client plays
        // it itself (`ProbeOrigin::Passthrough`), or when it probed as HLS and
        // the client can reach it, whatever its URL says. Proxied, its
        // relative variant and segment URLs would resolve against our own URL.
        if let Some(url) = si
            .passthrough_hls_url()
            .or_else(|| {
                media
                    .probes_as_hls()
                    .then(|| si.client_reachable_url())
                    .flatten()
            })
            && db::Media::get_by_id(
                &state
                    .ctx
                    .db,
                &id,
            )
            .await?
            .is_some_and(|item| item.is_live())
        {
            return Ok(axum::response::Redirect::temporary(url).into_response());
        }
        // If the producing addon has http_redirect_stream enabled, issue a 302
        // directly to the stream URL instead of proxying bytes through remux.
        // Only a URL the client can open itself qualifies: `client_reachable_url`
        // returns None for a host only remux can reach, for a stream carrying
        // `notWebReady`, and for one whose request headers only remux would
        // send. A client redirected to any of those either fails to connect or
        // is rejected by the origin.
        if let (Some(addon_id), Some(url)) = (si.addon_id, si.client_reachable_url())
            && state
                .ctx
                .addons
                .get(addon_id)
                .map(|a| {
                    a.row
                        .http_redirect_stream
                })
                .unwrap_or(false)
        {
            return Ok(axum::response::Redirect::temporary(url).into_response());
        }

        let resp = if let Some(addon_id) = descriptor.addon_id() {
            let addon = state
                .ctx
                .addons
                .get(addon_id)
                .context_not_found("addon not found")?;
            addon
                .stream
                .as_ref()
                .context_not_found("addon does not support streams")?
                .serve_stream(&descriptor, &headers)
                .await?
        } else if let crate::stream::StreamDescriptor::Http {
            url,
            request_headers,
            response_headers,
        } = descriptor
        {
            crate::stream::HttpSource {
                url: url.clone(),
                request_headers: request_headers.clone(),
                response_headers: response_headers.clone(),
            }
            .serve_with_downloading_clip(&headers, !download)
            .await?
        } else {
            descriptor
                .clone()
                .into_source()
                .serve(&state, &headers)
                .await?
        };
        return Ok(resp.into_response());
    }

    let url = descriptor.server_input(
        media.id,
        state
            .ctx
            .config
            .port,
    );

    // Progressive transcode/remux: only reached when Static=false.
    let wants_stream_selection = q
        .audio_stream_index
        .is_some()
        || q.subtitle_stream_index
            .is_some();
    let container = q
        .container
        .as_deref()
        .unwrap_or("mp4")
        .to_string();
    let video_codec = resolved_codecs.video;
    let audio_codec = resolved_codecs.audio;
    // Keep a copy before the video_codec is moved into params (needed for Content-Type logic)
    let is_copy_video = video_codec.is_copy();

    info!(
        "starting progressive transcode for: {:?} (container={}, vcodec={}, acodec={}, start_ticks={:?}, bitrate={:?}, video_transcoding={})",
        &media.title,
        container,
        video_codec,
        audio_codec,
        q.start_time_ticks,
        q.video_bit_rate,
        encoding_opts
            .enable_video_transcoding
            .unwrap_or(true)
    );
    let source_video_stream = media
        .probe_data
        .as_ref()
        .and_then(|p| p.video_stream());
    let source_video_codec = source_video_stream
        .as_ref()
        .and_then(|s| {
            s.codec
                .clone()
        });
    let source_video_range_type = source_video_stream
        .as_ref()
        .and_then(|s| s.video_range_type);
    let source_frame_rate = source_video_stream
        .as_ref()
        .and_then(|s| s.real_frame_rate);
    let source_audio_codec = source_audio.and_then(|s| {
        s.codec
            .clone()
    });
    // Copying audio the output container can't carry makes ffmpeg fail
    // mid-stream. Encode it instead, or refuse if audio transcoding is off.
    let format = ProgressiveFormat::for_request(&container, video_codec.is_copy());
    let audio_codec = if audio_codec.is_copy()
        && !format.can_copy_audio(source_audio_codec.as_deref())
    {
        if !permissions.audio_transcoding {
            return Err(anyhow!("Forbidden")
                .context_forbidden("Progressive playback requires audio transcoding"));
        }
        CodecTarget::from(format.fallback_audio_codec())
    } else {
        audio_codec
    };
    let burn_subtitle_prog = resolved_codecs.burn_subtitle;

    // Fast path: a Matroska source requested as Matroska is already the exact
    // output the client wants. Copy/copy MP4 requests are also promoted to
    // Matroska by `build_progressive_args`. Serve the source directly so its
    // Range support is preserved; piping FFmpeg's stdout cannot seek (#438).
    // Requests that select streams, burn subtitles, or seek by timestamp
    // still need FFmpeg.
    let source_is_mkv = matches!(
        media
            .probe_data
            .as_ref()
            .and_then(|p| p
                .container
                .as_ref()),
        Some(VideoContainer::Mkv)
    );
    if is_copy_video
        && source_is_mkv
        && !matches!(&descriptor, crate::stream::StreamDescriptor::Rtsp { .. })
        && can_serve_mkv_source_directly(
            &container,
            requested_audio_codec.as_deref(),
            q.audio_bit_rate
                .is_some()
                || q.audio_channels
                    .is_some(),
        )
        && !wants_stream_selection
        && !burn_subtitle_prog
        && q.start_time_ticks
            .unwrap_or(0)
            == 0
    {
        record_served(ServedPlayback::Direct);
        let resp = if let Some(addon_id) = descriptor.addon_id() {
            let addon = state
                .ctx
                .addons
                .get(addon_id)
                .context_not_found("addon not found")?;
            addon
                .stream
                .as_ref()
                .context_not_found("addon does not support streams")?
                .serve_stream(&descriptor, &headers)
                .await?
        } else if let crate::stream::StreamDescriptor::Http {
            url,
            request_headers,
            response_headers,
        } = descriptor
        {
            crate::stream::HttpSource {
                url: url.clone(),
                request_headers: request_headers.clone(),
                response_headers: response_headers.clone(),
            }
            .serve_with_downloading_clip(&headers, !download)
            .await?
        } else {
            descriptor
                .clone()
                .into_source()
                .serve(&state, &headers)
                .await?
        };
        return Ok(resp.into_response());
    }

    // The engine transparently promotes copy+mp4 → matroska (no BSF needed for Matroska).
    // Reflect that in both the progress metadata and Content-Type so players don't get confused.
    let effective_container = if is_copy_video && container == "mp4" {
        "mkv"
    } else {
        container.as_str()
    };

    let accelerator = hw_accel::for_source(
        &encoding_opts,
        source_video_codec.as_deref(),
        source_video_stream.and_then(crate::playback::probe::stream_bit_depth),
    );
    let effective_video_br = crate::playback::engine::effective_video_bitrate(
        media
            .probe_data
            .as_ref()
            .and_then(|p| p.video_bitrate()),
        q.video_bit_rate,
        q.max_streaming_bitrate,
    );
    let runtime_ticks = media
        .probe_data
        .as_ref()
        .and_then(|p| p.run_time_ticks)
        .filter(|&ticks| ticks > 0)
        .or_else(|| {
            media
                .runtime
                .filter(|&secs| secs > 0)
                .map(|secs| secs.saturating_mul(10_000_000))
        })
        .unwrap_or(0);
    let effective_audio_br = if audio_codec.is_copy() {
        source_audio
            .and_then(|s| s.bit_rate)
            .unwrap_or(0)
    } else {
        q.audio_bit_rate
            .unwrap_or(0)
    };
    let progress_bitrate = if is_copy_video {
        media
            .probe_data
            .as_ref()
            .and_then(|p| p.bitrate)
    } else {
        Some(i64::from(effective_video_br).saturating_add(effective_audio_br))
    };
    let (progress_width, progress_height) = progressive_output_dimensions(
        source_video_stream.and_then(|s| s.width),
        source_video_stream.and_then(|s| s.height),
        q.max_width,
        q.max_height,
        is_copy_video,
    );
    let source_audio_channels = source_audio.and_then(|s| s.channels);
    let progress_audio_channels = if audio_codec.is_copy() {
        source_audio_channels
    } else {
        match (q.audio_channels, source_audio_channels) {
            (Some(req), Some(src)) => Some(req.min(src)),
            (Some(req), None) => Some(req),
            (None, src) => src,
        }
    }
    .map(|v| v as i32);
    let progress_hw_accel = (!is_copy_video && accelerator.is_hw()).then(|| {
        accelerator
            .as_type()
            .to_string()
    });
    let progress = Arc::new(ProgressiveProgress::new(
        runtime_ticks,
        q.start_time_ticks
            .unwrap_or(0),
        effective_container,
        progress_bitrate,
        progress_width,
        progress_height,
        progress_audio_channels,
        progress_hw_accel,
    ));

    record_served(ServedPlayback::Ffmpeg {
        video: FfmpegTrack::new(&video_codec.clone(), source_video_codec.as_deref()),
        audio: FfmpegTrack::new(&audio_codec.clone(), source_audio_codec.as_deref()),
        progress: Some(progress.clone()),
    });

    let params = crate::playback::engine::ProgressiveTranscodeParams {
        input_url: url,
        input_is_hls: media.probes_as_hls(),
        container: container.clone(),
        video_codec: video_codec.clone(),
        audio_codec: audio_codec.clone(),
        start_time_ticks: q.start_time_ticks,
        // The probed run time of this source, else the item's; the
        // progressive muxer declares it upfront (see `duration_ticks`).
        // Reuses `runtime_ticks`, whose seconds-to-ticks conversion
        // saturates instead of overflowing.
        duration_ticks: Some(runtime_ticks).filter(|ticks| *ticks > 0),
        max_width: q
            .max_width
            .map(|v| v as u32),
        max_height: q
            .max_height
            .map(|v| v as u32),
        video_bitrate: Some(effective_video_br),
        audio_bitrate: q
            .audio_bit_rate
            .map(|v| v as u32),
        audio_channels: q
            .audio_channels
            .map(|v| v as u32),
        // ffmpeg maps the probed streams by their place in the file, never
        // by the client's index (see `InputTrack`).
        audio_track: media
            .probe_data
            .as_ref()
            .zip(source_audio)
            .and_then(|(probe, audio)| InputTrack::of(probe, audio)),
        subtitle_track: media
            .probe_data
            .as_ref()
            .and_then(|probe| InputTrack::subtitle(probe, q.subtitle_stream_index)),
        burn_subtitle: burn_subtitle_prog,
        subtitle_width: None,
        subtitle_height: None,
        encoding_preset: encoding_opts.encoding_preset,
        source_video_codec,
        source_audio_codec,
        source_frame_rate,
        hevc_copy_tag: q
            .video_codec_tag
            .clone(),
        accelerator,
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
        normalize_audio_loudness: encoding_opts
            .normalize_audio_loudness
            .unwrap_or(false),
        output_path: None,
        rw_timeout_us: None,
    };

    // Downloads of HLS sources spool to a seekable cache file (see
    // `serve_spooled_download`) instead of piping FFmpeg stdout: the
    // Matroska muxer cannot write its header to a pipe for sources whose
    // AAC has no usable extradata, and a finished file serves with
    // Content-Length and Range so clients can resume.
    if download && media.probes_as_hls() && !resolved_codecs.direct_play_only {
        let item_is_live = db::Media::get_by_id(
            &state
                .ctx
                .db,
            &id,
        )
        .await?
        .is_some_and(|item| item.is_live());
        if !item_is_live {
            // Only a probed run time may reject a finished spool: the item's
            // metadata run time is a catalogue figure that can be minutes off,
            // and a rejected spool is deleted, so every retry would fail too.
            // MPEG-TS durations cannot be probed reliably, so they are not
            // validated either.
            let expected_secs =
                if format == crate::playback::engine::ProgressiveFormat::Mpegts {
                    None
                } else {
                    media
                        .probe_data
                        .as_ref()
                        .and_then(|p| p.run_time_ticks)
                        .filter(|ticks| *ticks > 0)
                        .map(|ticks| {
                            (ticks
                                .saturating_sub(
                                    q.start_time_ticks
                                        .unwrap_or(0),
                                )
                                .max(0)) as f64
                                / 10_000_000.0
                        })
                        .filter(|secs| *secs > 0.0)
                };
            return serve_spooled_download(
                &state,
                &headers,
                params,
                &format,
                expected_secs,
                Some(progress.clone()),
            )
            .await;
        }
        // A live playlist never ends: a spool of it would grow forever and
        // never publish. Keep the static branch's live handling instead -
        // redirect when the client can open the source itself, else refuse.
        if let Some(url) = si
            .passthrough_hls_url()
            .or_else(|| {
                media
                    .probes_as_hls()
                    .then(|| si.client_reachable_url())
                    .flatten()
            })
        {
            return Ok(axum::response::Redirect::temporary(url).into_response());
        }
        return Err(anyhow!("live streams cannot be downloaded")
            .context_bad_request("live streams cannot be downloaded"));
    }

    let stream =
        crate::playback::engine::start_progressive_transcode(params, Some(progress))?;
    let body = Body::from_stream(stream);

    let content_type = match effective_container {
        "ts" | "mpegts" => "video/mp2t",
        "webm" => "video/webm",
        "mkv" | "matroska" => "video/x-matroska",
        _ => "video/mp4",
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Cache-Control", "no-cache, no-store")
        .body(body)
        .unwrap())
}

/// Returns additional parts for a multi-file video item.
#[get("/videos/{id}/additionalparts")]
pub async fn video_additional_parts(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
    Path(_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    Ok(Json(api::BaseItemDtoQueryResult::default()))
}

#[get("/audio/{id}/universal")]
pub async fn audio_universal(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(id): Path<Uuid>,
    Query(q): Query<UniversalAudioQuery>,
) -> Result<impl IntoResponse> {
    let mut media = db::Media::get_by_id(
        &state
            .ctx
            .db,
        &id,
    )
    .await?
    .context_not_found("track not found")?;

    let _ = state
        .ctx
        .addons
        .refresh_streams(
            &mut media,
            &state.ctx,
            Some(
                session
                    .user
                    .id,
            ),
        )
        .await
        .inspect_err(|e| error!("refresh_streams failed: {e:#}"));

    let play_session_id = q
        .play_session_id
        .unwrap_or_else(|| {
            common::get_uuid()
                .as_simple()
                .to_string()
        });

    // Like Jellyfin: a source the client lists in `Container` is served as is,
    // anything else is transcoded to HLS. Inspect the very source the static
    // endpoint will serve (same lookup as PlaybackInfo and `/stream`), and pin
    // it in the redirect so both sides agree.
    let source = crate::services::stream_service::StreamService::lookup(
        &state.ctx,
        id,
        q.media_source_id,
        Some(
            &session
                .device
                .id,
        ),
        Some(
            session
                .user
                .id,
        ),
    )
    .await
    .ok();
    let direct = source
        .as_ref()
        .and_then(|s| {
            s.probe_data
                .as_ref()
        })
        .is_some_and(|p| {
            universal_can_direct_play(
                q.container
                    .as_deref(),
                p.container
                    .as_ref(),
                p.media_streams
                    .iter()
                    .find(|s| s.type_ == api::MediaStreamType::Audio)
                    .and_then(|s| {
                        s.codec
                            .as_deref()
                    }),
            )
        });
    let source_id = source
        .as_ref()
        .map_or(id, |s| s.id);

    let token = session
        .device
        .access_token
        .expose();
    let url = if direct {
        format!(
            "/audio/{id}/stream?Static=true&PlaySessionId={play_session_id}&MediaSourceId={source_id}&ApiKey={token}"
        )
    } else {
        format!(
            "/videos/{id}/master.m3u8?PlaySessionId={play_session_id}&MediaSourceId={id}&VideoCodec=copy&AudioCodec=aac&ApiKey={token}"
        )
    };

    Ok(axum::response::Redirect::temporary(&url).into_response())
}

/// Whether the client's `Container` list (comma separated) covers the source.
/// An entry must name the source's container, optionally qualified with its
/// audio codec as `container|codec`. A codec alone says nothing about the
/// container (AAC inside Matroska), so it never matches.
fn universal_can_direct_play(
    client_containers: Option<&str>,
    source_container: Option<&remux_sdks::remux::VideoContainer>,
    source_audio_codec: Option<&str>,
) -> bool {
    let (Some(list), Some(container)) = (client_containers, source_container) else {
        return false;
    };
    let container = container.to_string();
    let same_container = |wanted: &str| {
        let wanted = wanted.trim();
        wanted.eq_ignore_ascii_case(&container)
            || matches!(
                (
                    wanted.parse::<remux_sdks::remux::VideoContainer>(),
                    container.parse::<remux_sdks::remux::VideoContainer>()
                ),
                (Ok(a), Ok(b)) if a == b
            )
    };
    list.split(',')
        .any(|entry| match entry.split_once('|') {
            Some((c, codec)) => {
                same_container(c)
                    && source_audio_codec
                        .is_some_and(|a| a.eq_ignore_ascii_case(codec.trim()))
            }
            None => same_container(entry),
        })
}

#[query]
pub struct UniversalAudioQuery {
    pub container: Option<String>,
    #[serde(alias = "playSessionId")]
    pub play_session_id: Option<String>,
    #[serde(alias = "mediaSourceId")]
    pub media_source_id: Option<Uuid>,
}

/// Smallest and largest body a bitrate test may ask for. Jellyfin's range;
/// outside it the request is rejected rather than answered with a different
/// size, because a client divides by the size it asked for.
const BITRATE_TEST_DEFAULT_BYTES: u64 = 102_400;
const BITRATE_TEST_MAX_BYTES: u64 = 100_000_000;
const BITRATE_TEST_CHUNK_BYTES: u64 = 64 * 1024;

/// Bitrate test endpoint - returns a body of the requested size for bandwidth measurement.
///
/// The body is random and streamed in chunks: random so compression on the
/// way (a proxy) cannot shrink it and inflate the measured speed, streamed so
/// the first byte leaves immediately instead of after building the whole body.
#[get("/playback/bitratetest")]
pub async fn playback_bitratetest_sized(
    Query(q): Query<BitrateTestQuery>,
) -> Result<impl IntoResponse> {
    let size = q
        .size
        .unwrap_or(BITRATE_TEST_DEFAULT_BYTES);
    (1..=BITRATE_TEST_MAX_BYTES)
        .contains(&size)
        .then_some(())
        .context_bad_request(&format!(
            "The requested size must be between 1 and {BITRATE_TEST_MAX_BYTES}"
        ))?;
    let body = futures_util::stream::unfold(size, |left| async move {
        if left == 0 {
            return None;
        }
        let len = left.min(BITRATE_TEST_CHUNK_BYTES) as usize;
        let mut chunk = vec![0u8; len];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut chunk);
        Some((
            Ok::<_, io::Error>(bytes::Bytes::from(chunk)),
            left - len as u64,
        ))
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", size.to_string())
        .header("Content-Encoding", "identity")
        .header("Cache-Control", "no-store")
        .body(Body::from_stream(body))
        .unwrap())
}

#[query]
pub struct BitrateTestQuery {
    pub size: Option<u64>,
}

#[cfg(test)]
mod tests {
    use http::{StatusCode, header::HeaderValue};
    use remux_sdks::remux::VideoContainer;
    use serde_json::json;

    use crate::integration_test::{
        assert_api_keys_are_real, auth_header_with_token, authenticated_server,
        insert_test_source, insert_test_source_of_kind,
        insert_test_source_with_external_subtitle, new_test_server,
    };

    /// The binge group one episode was served from is what the series' other
    /// episodes rank first, and its torrent what the season's other episodes
    /// rank first, for that user only.
    #[tokio::test]
    async fn selection_remembers_the_release_per_user_series_and_season() {
        use super::{Release, SourceSelection};
        use crate::{db, integration_test::seed_episode};

        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let first = seed_episode(ctx).await;
        let episode = |parent_id, idx, parent_idx| db::Media {
            title: format!("Episode {parent_idx}x{idx}"),
            kind: db::MediaKind::Episode,
            parent_id,
            grandparent_id: first.grandparent_id,
            idx: Some(idx),
            parent_idx: Some(parent_idx),
            ..Default::default()
        };
        let mut second = episode(first.parent_id, 2, 1);
        second
            .save(&ctx.db)
            .await
            .unwrap();
        let mut season_two = db::Media {
            title: "Season 2".into(),
            kind: db::MediaKind::Season,
            parent_id: first.grandparent_id,
            grandparent_id: first.grandparent_id,
            idx: Some(2),
            ..Default::default()
        };
        season_two
            .save(&ctx.db)
            .await
            .unwrap();
        let mut next_season = episode(Some(season_two.id), 1, 2);
        next_season
            .save(&ctx.db)
            .await
            .unwrap();
        let movie = insert_test_source(ctx).await;
        let cfg = crate::api::ServerConfiguration::default();
        let load = async |user: &db::User, id| {
            SourceSelection::load(
                ctx,
                user,
                id,
                None,
                &cfg,
                Default::default(),
                Default::default(),
            )
            .await
        };
        let release = Release {
            binge_group: Some("addon|1080p|GROUP".into()),
            info_hash: Some("abc123".into()),
        };

        assert_eq!(
            load(&user, second.id)
                .await
                .prefs(None, None)
                .continuation,
            Default::default()
        );
        load(&user, first.id)
            .await
            .remember_release(ctx, &release);
        let continuation = |selection: &SourceSelection| {
            let prefs = selection.prefs(None, None);
            (
                prefs
                    .continuation
                    .binge_group
                    .map(str::to_string),
                prefs
                    .continuation
                    .info_hash
                    .map(str::to_string),
            )
        };
        assert_eq!(
            continuation(&load(&user, second.id).await),
            (
                release
                    .binge_group
                    .clone(),
                release
                    .info_hash
                    .clone()
            ),
            "a sibling continues the group and the season's torrent"
        );
        assert_eq!(
            continuation(&load(&user, next_season.id).await),
            (
                release
                    .binge_group
                    .clone(),
                None
            ),
            "the next season continues the group, not the pack"
        );
        let other_user = db::User {
            id: uuid::Uuid::new_v4(),
            ..user.clone()
        };
        assert_eq!(
            continuation(&load(&other_user, second.id).await),
            (None, None)
        );

        let selection = load(&user, movie.id).await;
        selection.remember_release(ctx, &release);
        assert_eq!(
            (selection.series_id, selection.season_id),
            (None, None),
            "a movie has no series"
        );
    }

    #[tokio::test]
    async fn bitrate_test_returns_exactly_the_requested_size() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        for size in [1usize, 65_536, 65_537, 300_000] {
            let response = server
                .get(&format!("/playback/bitratetest?size={size}"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await;
            response.assert_status_ok();
            assert_eq!(
                response.header(http::header::CONTENT_LENGTH),
                size.to_string()
                    .as_str()
            );
            assert_eq!(
                response
                    .as_bytes()
                    .len(),
                size
            );
        }

        let body = server
            .get("/playback/bitratetest?size=200000")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .into_bytes();
        assert!(
            body.iter()
                .any(|b| *b != 0),
            "a zero-filled body would compress away on the wire"
        );

        let default = server
            .get("/playback/bitratetest")
            .add_header(http::header::AUTHORIZATION, auth)
            .await;
        default.assert_status_ok();
        assert_eq!(
            default
                .as_bytes()
                .len(),
            102_400
        );
    }

    #[tokio::test]
    async fn bitrate_test_rejects_sizes_it_will_not_serve() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        for size in ["0", "-1", "100000001", "1000000000", "abc"] {
            let response = server
                .get(&format!("/playback/bitratetest?size={size}"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .expect_failure()
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::BAD_REQUEST,
                "size={size}"
            );
        }
    }

    /// A device whose profile carries a `MaxStaticBitrate` gets the release below
    /// it first, whether the profile comes with the request or was stored by
    /// capabilities. A client that sends a different profile later replaces it.
    #[tokio::test]
    async fn a_device_bitrate_ceiling_picks_the_version_that_fits() {
        use crate::integration_test::seed_movie;

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let owner = seed_movie(ctx).await;
        let now = chrono::Utc::now().naive_utc();
        for (name, bitrate) in [("heavy", 50_000_000), ("light", 5_000_000)] {
            let template = insert_test_source(ctx).await;
            let mut probe = template
                .probe_data
                .unwrap();
            probe.bitrate = Some(bitrate);
            let mut release = crate::db::Media {
                title: name.to_string(),
                kind: crate::db::MediaKind::Stream,
                parent_id: Some(owner.id),
                stream_info: template.stream_info,
                probe_data: Some(probe),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            release
                .save(&ctx.db)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc() - chrono::Duration::seconds(5))
            .bind(owner.id)
            .execute(&ctx.db)
            .await
            .unwrap();

        let ranked = async |body: serde_json::Value| {
            let resp = server
                .post(&format!("/items/{}/playbackinfo", owner.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&body)
                .await;
            resp.assert_status_ok();
            let body: serde_json::Value = resp.json();
            body["MediaSources"][0]["Bitrate"]
                .as_i64()
                .unwrap()
        };
        let profile = |static_bitrate: Option<i64>| {
            let mut profile = json!({
                "Name": "Remux Client",
                "DirectPlayProfiles": [
                    { "Type": "Video", "Container": "*", "VideoCodec": "*", "AudioCodec": "*" }
                ],
                "TranscodingProfiles": [],
                "CodecProfiles": []
            });
            if let Some(bitrate) = static_bitrate {
                profile["MaxStaticBitrate"] = json!(bitrate);
            }
            profile
        };

        assert_eq!(
            ranked(json!({})).await,
            50_000_000,
            "without a ceiling the heavier release leads"
        );

        // Reported through capabilities, then used by a request that sends no profile.
        server
            .post("/sessions/capabilities/full")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({
                "PlayableMediaTypes": ["Video"],
                "DeviceProfile": profile(Some(8_000_000))
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(ranked(json!({})).await, 5_000_000);

        // Sent with the request itself.
        assert_eq!(
            ranked(json!({ "DeviceProfile": profile(Some(8_000_000)) })).await,
            5_000_000
        );

        // Zero is no ceiling.
        assert_eq!(
            ranked(json!({ "DeviceProfile": profile(Some(0)) })).await,
            50_000_000
        );

        // A later profile without one replaces it: the client has to send it
        // in both places.
        assert_eq!(
            ranked(json!({ "DeviceProfile": profile(None) })).await,
            50_000_000
        );
        assert_eq!(ranked(json!({})).await, 50_000_000);
    }

    async fn device_user(ctx: &crate::AppContext, token: &str) -> uuid::Uuid {
        crate::db::auth::Device::get_by_access_token(&ctx.db, token)
            .await
            .unwrap()
            .unwrap()
            .user_id
    }

    #[test]
    fn universal_direct_plays_only_what_the_client_lists() {
        use remux_sdks::remux::VideoContainer;
        let webm = VideoContainer::Webm;
        let list = Some("mp3,aac,m4a|aac,flac");
        // Container list names neither webm nor opus: transcode.
        assert!(!super::universal_can_direct_play(
            list,
            Some(&webm),
            Some("opus")
        ));
        // A listed codec alone is not enough: AAC inside WebM/Matroska stays
        // unreadable for the client.
        assert!(!super::universal_can_direct_play(
            list,
            Some(&webm),
            Some("aac")
        ));
        assert!(!super::universal_can_direct_play(
            list,
            Some(&VideoContainer::Mkv),
            Some("aac")
        ));
        // Listed by container, and by container|codec pair.
        assert!(super::universal_can_direct_play(
            Some("webm"),
            Some(&webm),
            Some("opus")
        ));
        assert!(super::universal_can_direct_play(
            Some("mp4|aac"),
            Some(&VideoContainer::Mp4),
            Some("AAC")
        ));
        assert!(!super::universal_can_direct_play(
            Some("mp4|aac"),
            Some(&VideoContainer::Mp4),
            Some("alac")
        ));
        assert!(!super::universal_can_direct_play(
            None,
            Some(&webm),
            Some("opus")
        ));
        // Unprobed source: nothing to negotiate on.
        assert!(!super::universal_can_direct_play(list, None, None));
    }

    #[test]
    fn mkv_source_direct_path_accepts_bare_and_copy_mkv_requests() {
        assert!(super::can_serve_mkv_source_directly("mkv", None, false));
        assert!(super::can_serve_mkv_source_directly(
            "mkv",
            Some("copy"),
            false
        ));
        assert!(super::can_serve_mkv_source_directly(
            "matroska",
            Some("COPY"),
            false
        ));
        assert!(!super::can_serve_mkv_source_directly(
            "mkv",
            Some("aac"),
            false
        ));
        assert!(!super::can_serve_mkv_source_directly("mkv", None, true));

        // A copy/copy MP4 request is remuxed as Matroska by FFmpeg, whereas
        // omitting AudioCodec retains its progressive AAC default.
        assert!(super::can_serve_mkv_source_directly(
            "mp4",
            Some("copy"),
            false
        ));
        assert!(!super::can_serve_mkv_source_directly("mp4", None, false));
    }

    #[tokio::test]
    async fn progressive_refuses_uncopyable_audio_when_audio_transcoding_is_disabled() {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db, stream,
        };

        let (server, guard, token) = authenticated_server().await;
        let fixture = std::env::temp_dir()
            .join(format!("remux-flac-{}.mkv", uuid::Uuid::new_v4()));
        tokio::fs::write(&fixture, b"0123456789abcdef")
            .await
            .unwrap();

        let now = chrono::Utc::now().naive_utc();
        let mut media = db::Media {
            title: "FLAC fixture".to_string(),
            kind: db::MediaKind::Stream,
            stream_info: Some(stream::StreamInfo {
                descriptor: stream::StreamDescriptor::Local(fixture.clone()),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                container: Some(VideoContainer::Mkv),
                media_streams: vec![
                    MediaStream {
                        codec: Some("h264".to_string()),
                        type_: MediaStreamType::Video,
                        index: 0,
                        ..Default::default()
                    },
                    MediaStream {
                        codec: Some("flac".to_string()),
                        type_: MediaStreamType::Audio,
                        index: 1,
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
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        // Remuxing stays allowed, so this reaches the progressive ffmpeg path
        // with audio forced to copy.
        let mut encoding = crate::api::EncodingOptions::default();
        encoding.enable_audio_transcoding = Some(false);
        crate::db::Settings::set_encoding_config(
            &guard
                .0
                .db,
            &encoding,
        )
        .await
        .unwrap();

        let response = server
            .get(&format!(
                "/videos/{}/stream.ts?VideoCodec=copy&AudioCodec=aac",
                media.id,
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .expect_failure()
            .await;
        response.assert_status(StatusCode::FORBIDDEN);

        tokio::fs::remove_file(fixture)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn bare_mkv_stream_preserves_range_requests() {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db, stream,
        };

        let (server, guard, token) = authenticated_server().await;
        let fixture = std::env::temp_dir()
            .join(format!("remux-range-{}.mkv", uuid::Uuid::new_v4()));
        tokio::fs::write(&fixture, b"0123456789abcdef")
            .await
            .unwrap();

        let now = chrono::Utc::now().naive_utc();
        let mut media = db::Media {
            title: "MKV range fixture".to_string(),
            kind: db::MediaKind::Stream,
            stream_info: Some(stream::StreamInfo {
                descriptor: stream::StreamDescriptor::Local(fixture.clone()),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                container: Some(VideoContainer::Mkv),
                media_streams: vec![
                    MediaStream {
                        codec: Some("h264".to_string()),
                        ref_frames: Some(1),
                        type_: MediaStreamType::Video,
                        index: 0,
                        ..Default::default()
                    },
                    MediaStream {
                        codec: Some("aac".to_string()),
                        type_: MediaStreamType::Audio,
                        index: 1,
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
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        let auth = auth_header_with_token(&token);
        let response = server
            .get(&format!("/videos/{}/stream.mkv", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_header(http::header::RANGE, HeaderValue::from_static("bytes=4-7"))
            .await;

        response.assert_status(StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.header("content-range"), "bytes 4-7/16");
        assert_eq!(response.header("accept-ranges"), "bytes");

        // Client codec parameters must not override disabled playback processing.
        // The progressive endpoint may serve the original bytes, but an HLS request
        // must fail because redirecting it to raw media changes the requested protocol.
        let mut encoding = crate::api::EncodingOptions::default();
        encoding.enable_remuxing = Some(false);
        encoding.enable_video_transcoding = Some(false);
        encoding.enable_audio_transcoding = Some(false);
        crate::db::Settings::set_encoding_config(
            &guard
                .0
                .db,
            &encoding,
        )
        .await
        .unwrap();

        let playback_info = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "EnableDirectPlay": false,
                "EnableDirectStream": true,
                "EnableTranscoding": true
            }))
            .await;
        playback_info.assert_status_ok();
        playback_info.assert_json_contains(&json!({
            "MediaSources": [{
                "SupportsDirectPlay": true,
                // The unchanged file through the server needs no processing.
                "SupportsDirectStream": true,
                "SupportsTranscoding": false
            }]
        }));
        let playback_body: serde_json::Value = playback_info.json();
        assert!(
            playback_body["MediaSources"][0]
                .get("TranscodingUrl")
                .map_or(true, serde_json::Value::is_null),
            "direct-play-only response must not advertise a transcode URL"
        );

        let forced_play_session_id = "forced-direct-play";
        let transcode_attempt = server
            .get(&format!(
                "/videos/{}/stream.mkv?PlaySessionId={forced_play_session_id}&VideoCodec=h264&AudioCodec=aac",
                media.id,
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_header(http::header::RANGE, HeaderValue::from_static("bytes=8-11"))
            .await;
        transcode_attempt.assert_status(StatusCode::PARTIAL_CONTENT);
        assert_eq!(transcode_attempt.header("content-range"), "bytes 8-11/16");

        let forced_hls = server
            .get(&format!(
                "/videos/{}/master.m3u8?PlaySessionId={forced_play_session_id}&MediaSourceId={}&VideoCodec=h264&AudioCodec=aac",
                media.id, media.id,
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .await;
        forced_hls.assert_status(StatusCode::FORBIDDEN);

        // The progressive endpoint ultimately served the original file, so it
        // must correct the client's initial direct-stream decision, and later
        // client reports must not overwrite what the server recorded.
        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id,
                "MediaSourceId": media.id,
                "PlaySessionId": forced_play_session_id,
                "PlayMethod": "DirectStream"
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            guard
                .0
                .sessions
                .get(forced_play_session_id)
                .and_then(|session| session.play_method),
            Some("DirectPlay".to_string())
        );

        server
            .post("/sessions/playing/progress")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id,
                "PlaySessionId": forced_play_session_id,
                "PlayMethod": "Transcode",
                "PositionTicks": 10_000_000
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            guard
                .0
                .sessions
                .get(forced_play_session_id)
                .and_then(|session| session.play_method),
            Some("DirectPlay".to_string())
        );

        // Without a server-recorded method, client reports are still clamped
        // to what the user's permissions allow, on start and on progress.
        let client_play_session_id = "client-reported-only";
        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id,
                "MediaSourceId": media.id,
                "PlaySessionId": client_play_session_id,
                "PlayMethod": "DirectPlay"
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
                "ItemId": media.id,
                "PlaySessionId": client_play_session_id,
                "PlayMethod": "Transcode",
                "PositionTicks": 10_000_000
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            guard
                .0
                .sessions
                .get(client_play_session_id)
                .and_then(|session| session.play_method),
            Some("DirectPlay".to_string())
        );

        tokio::fs::remove_file(fixture)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn hls_download_takes_progressive_path_and_file_download_stays_direct() {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db, stream,
        };

        // The progressive path spawns FFmpeg; skip where it (or ffprobe,
        // which probing the fixture uses) is not installed.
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

        // One real MPEG-TS segment, generated rather than committed as a
        // binary fixture: two seconds of lavfi testsrc, video only.
        let dir = tempfile::tempdir().unwrap();
        let seg_path = dir
            .path()
            .join("seg0.ts");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=64x64:rate=5",
                "-an",
                "-c:v",
                "mpeg4",
                "-f",
                "mpegts",
            ])
            .arg(&seg_path)
            .status()
            .unwrap();
        assert!(status.success());
        let seg_bytes = std::fs::read(&seg_path).unwrap();

        let upstream = httpmock::MockServer::start();
        upstream.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/master.m3u8");
            then.status(200)
                .header("Content-Type", "application/vnd.apple.mpegurl")
                .body("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=64x64,CODECS=\"mp4v.20\"\nmedia.m3u8\n");
        });
        upstream.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/media.m3u8");
            then.status(200)
                .header("Content-Type", "application/vnd.apple.mpegurl")
                .body("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:2.000,\nseg0.ts\n#EXTINF:2.000,\nseg0.ts\n#EXT-X-ENDLIST\n");
        });
        upstream.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/seg0.ts");
            then.status(200)
                .header("Content-Type", "video/mp2t")
                .body(seg_bytes.clone());
        });

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let now = chrono::Utc::now().naive_utc();

        let mut hls_media = db::Media {
            title: "HLS download fixture".to_string(),
            kind: db::MediaKind::Stream,
            stream_info: Some(stream::StreamInfo {
                descriptor: stream::StreamDescriptor::http(
                    upstream.url("/master.m3u8"),
                ),
                filename: Some("episode.m3u8".to_string()),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                container: Some(VideoContainer::Other("hls".to_string())),
                // Two 2s segments below; the progressive muxer declares
                // this run time upfront because a pipe cannot patch the
                // Matroska Duration element in afterwards.
                run_time_ticks: Some(40_000_000),
                media_streams: vec![MediaStream {
                    codec: Some("mpeg4".to_string()),
                    type_: MediaStreamType::Video,
                    index: 0,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        hls_media
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        // An HLS source downloads through the progressive path: one Matroska
        // file, named for what is actually served rather than the source's
        // `.m3u8` filename.
        let response = server
            .get(&format!("/items/{}/download", hls_media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        response.assert_status_ok();
        assert_eq!(response.header("content-type"), "video/x-matroska");
        let disposition = response
            .header("content-disposition")
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            disposition.contains("episode.mkv"),
            "unexpected content-disposition: {disposition}"
        );
        // While the spool is filling, the exact size is unknown: the response
        // carries hints (never a Content-Length that could truncate it) for a
        // client that wants to show a size or a percentage.
        assert_eq!(response.header("x-content-duration"), "4.000");
        let estimated: u64 = response
            .header("x-remux-estimated-size")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(estimated > 0);
        let body = response.as_bytes();
        assert!(
            body.len() > 10_000,
            "remuxed download body too small: {} bytes",
            body.len()
        );
        assert_eq!(&body[..4], &[0x1A, 0x45, 0xDF, 0xA3], "not Matroska/EBML");
        let first_body = body.to_vec();

        // A second request resumes from the completed spool file with Range.
        let response = server
            .get(&format!("/items/{}/download", hls_media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_header(http::header::RANGE, HeaderValue::from_static("bytes=4-7"))
            .await;
        response.assert_status(StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.header("content-range"),
            format!("bytes 4-7/{}", first_body.len())
        );
        assert_eq!(response.as_bytes(), &first_body[4..8]);

        // The saved file reports the source's run time, so players show
        // a finite duration and seek bar rather than a live buffer
        // window. (A seekable file would carry a patched-in Duration
        // either way; this pins the observable contract — the
        // DURATION-metadata declaration itself is pinned by the
        // args-level tests in engine.rs.)
        let downloaded = dir
            .path()
            .join("download.mkv");
        std::fs::write(&downloaded, body).unwrap();
        let probe = std::process::Command::new(crate::tools::ffprobe())
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&downloaded)
            .output()
            .unwrap();
        let reported: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap_or(f64::NAN);
        assert!(
            (reported - 4.0).abs() < 0.5,
            "downloaded Matroska should report the declared 4s duration, got {reported}"
        );

        // A file source still serves directly, Range included.
        let fixture = std::env::temp_dir()
            .join(format!("remux-download-{}.mkv", uuid::Uuid::new_v4()));
        tokio::fs::write(&fixture, b"0123456789abcdef")
            .await
            .unwrap();
        let mut file_media = db::Media {
            title: "File download fixture".to_string(),
            kind: db::MediaKind::Stream,
            stream_info: Some(stream::StreamInfo {
                descriptor: stream::StreamDescriptor::Local(fixture.clone()),
                filename: Some("movie.mkv".to_string()),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                container: Some(VideoContainer::Mkv),
                media_streams: vec![
                    MediaStream {
                        codec: Some("h264".to_string()),
                        type_: MediaStreamType::Video,
                        index: 0,
                        ..Default::default()
                    },
                    MediaStream {
                        codec: Some("aac".to_string()),
                        type_: MediaStreamType::Audio,
                        index: 1,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        file_media
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        let response = server
            .get(&format!("/items/{}/download", file_media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_header(http::header::RANGE, HeaderValue::from_static("bytes=4-7"))
            .await;
        response.assert_status(StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.header("content-range"), "bytes 4-7/16");
        assert_eq!(response.text(), "4567");

        // With remuxing disabled, FFmpeg must not start for an HLS download:
        // it keeps the static behaviour it had before (the playlist itself).
        let mut encoding = crate::api::EncodingOptions::default();
        encoding.enable_remuxing = Some(false);
        encoding.enable_video_transcoding = Some(false);
        encoding.enable_audio_transcoding = Some(false);
        crate::db::Settings::set_encoding_config(
            &guard
                .0
                .db,
            &encoding,
        )
        .await
        .unwrap();

        let response = server
            .get(&format!("/items/{}/download", hls_media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        response.assert_status_ok();
        assert_eq!(
            response.header("content-type"),
            "application/vnd.apple.mpegurl"
        );
        assert!(
            response
                .text()
                .starts_with("#EXTM3U")
        );

        tokio::fs::remove_file(&fixture)
            .await
            .unwrap();
    }

    #[test]
    fn range_start_offset_reads_only_a_start_offset() {
        use super::range_start_offset;

        let mut headers: headers::HeaderMap = Default::default();
        assert_eq!(range_start_offset(&headers), None);
        for (value, expected) in [
            ("bytes=0-", Some(0)),
            ("bytes=1234-", Some(1234)),
            ("bytes=1234-5678", Some(1234)),
            // suffix and unparsable forms are left to the completed file
            ("bytes=-500", None),
            ("bytes=abc-", None),
            ("items=0-", None),
        ] {
            headers.insert(
                http::header::RANGE,
                http::HeaderValue::from_str(value).unwrap(),
            );
            assert_eq!(range_start_offset(&headers), expected, "{value}");
        }
    }

    #[test]
    fn download_estimate_headers_are_hints_from_duration_and_bitrate() {
        use super::{download_estimate_headers, estimated_download_size};

        // One hour at 8 Mbps is 3.6 GB.
        assert_eq!(
            estimated_download_size(Some(3600 * 10_000_000), 8_000_000),
            Some(3_600_000_000)
        );
        assert_eq!(estimated_download_size(None, 8_000_000), None);
        assert_eq!(estimated_download_size(Some(0), 8_000_000), None);
        assert_eq!(estimated_download_size(Some(10_000_000), 0), None);
        assert_eq!(
            download_estimate_headers(Some(3600 * 10_000_000), Some(3_600_000_000)),
            vec![
                ("X-Content-Duration", "3600.000".to_string()),
                ("X-Remux-Estimated-Size", "3600000000".to_string()),
            ]
        );
        assert!(download_estimate_headers(None, None).is_empty());
    }

    #[tokio::test]
    async fn spool_tail_reports_failure_instead_of_clean_eof() {
        use super::{SpoolOutcome, tail_download_stream};
        use futures::StreamExt;

        // A reader tailing a failed spool gets the bytes written so
        // far and then an error, so hyper aborts the response instead
        // of ending it cleanly and letting the client save a truncated
        // file as the complete download.
        let dir = tempfile::tempdir().unwrap();
        let temp = dir
            .path()
            .join("k.mkv.part-test");
        std::fs::write(&temp, b"hello").unwrap();
        let (_tx, rx) = tokio::sync::watch::channel::<SpoolOutcome>(Some(Err(
            "ffmpeg spool exited: exit status: 1".to_string(),
        )));
        let items: Vec<_> = tail_download_stream(temp, None, rx)
            .collect()
            .await;
        assert_eq!(items.len(), 2, "bytes, then the failure");
        assert_eq!(
            &items[0]
                .as_ref()
                .unwrap()[..],
            b"hello"
        );
        let error = items[1]
            .as_ref()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("ffmpeg spool exited"),
            "unexpected tail error: {error}"
        );
    }

    #[tokio::test]
    async fn spool_tail_ends_cleanly_on_success() {
        use super::{SpoolOutcome, tail_download_stream};
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let temp = dir
            .path()
            .join("k.mkv.part-test");
        std::fs::write(&temp, b"hello").unwrap();
        let (_tx, rx) = tokio::sync::watch::channel::<SpoolOutcome>(Some(Ok(())));
        let items: Vec<_> = tail_download_stream(temp, None, rx)
            .collect()
            .await;
        assert_eq!(items.len(), 1);
        assert_eq!(
            &items[0]
                .as_ref()
                .unwrap()[..],
            b"hello"
        );
    }

    #[tokio::test]
    async fn spool_tail_falls_back_to_the_completed_file() {
        use super::{SpoolOutcome, tail_download_stream};
        use futures::StreamExt;

        // The rename beat the reader's open: the temp path is gone,
        // so the reader continues from the finished file instead of
        // ending empty.
        let dir = tempfile::tempdir().unwrap();
        let temp = dir
            .path()
            .join("k.mkv.part-test");
        let finished = dir
            .path()
            .join("k.mkv");
        std::fs::write(&finished, b"final-bytes").unwrap();
        let (_tx, rx) = tokio::sync::watch::channel::<SpoolOutcome>(Some(Ok(())));
        let items: Vec<_> = tail_download_stream(temp, Some(finished), rx)
            .collect()
            .await;
        assert_eq!(items.len(), 1);
        assert_eq!(
            &items[0]
                .as_ref()
                .unwrap()[..],
            b"final-bytes"
        );
    }

    #[tokio::test]
    async fn failed_spool_leaves_no_temp_or_final_file() {
        use super::{SpoolReady, download_spools, ensure_download_spool};

        // Like the progressive-path tests above, this spawns FFmpeg.
        let ffmpeg = crate::tools::ffmpeg();
        if std::process::Command::new(&ffmpeg)
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        // An upstream that 404s its playlist: FFmpeg cannot open the
        // input and exits nonzero, deterministically and fast.
        let upstream = httpmock::MockServer::start();

        let dir = tempfile::tempdir().unwrap();
        let temp_path = dir
            .path()
            .join("dead.mkv.part-test");
        let final_path = dir
            .path()
            .join("dead.mkv");
        let params = crate::playback::engine::ProgressiveTranscodeParams {
            input_url: upstream.url("/master.m3u8"),
            input_is_hls: true,
            container: "mkv".into(),
            video_codec: "copy".into(),
            audio_codec: "aac".into(),
            start_time_ticks: None,
            duration_ticks: None,
            max_width: None,
            max_height: None,
            video_bitrate: None,
            audio_bitrate: None,
            audio_channels: None,
            audio_track: None,
            subtitle_track: None,
            burn_subtitle: false,
            subtitle_width: None,
            subtitle_height: None,
            encoding_preset: None,
            source_video_codec: None,
            source_audio_codec: None,
            source_frame_rate: None,
            hevc_copy_tag: None,
            accelerator: Box::new(crate::playback::hw_accel::NoAccel),
            source_video_range_type: None,
            enable_tonemapping: false,
            enable_vpp_tonemapping: false,
            tonemapping_algorithm: "hable".into(),
            tonemapping_desat: 0.0,
            tonemapping_peak: 0.0,
            allow_hevc_encoding: false,
            allow_av1_encoding: false,
            h264_crf: 23,
            normalize_audio_loudness: false,
            output_path: None,
            rw_timeout_us: None,
        };
        let key = format!("failed-spool-test-{}", uuid::Uuid::new_v4());
        let ready = ensure_download_spool(
            key.clone(),
            params,
            temp_path.clone(),
            final_path.clone(),
            None,
            None,
        )
        .unwrap();
        let SpoolReady::Running(path, mut rx) = ready else {
            panic!("expected a running spool");
        };
        assert_eq!(path, temp_path);
        let outcome_ref = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            rx.wait_for(|o| o.is_some()),
        )
        .await
        .expect("spool outcome timed out")
        .expect("spool watch channel closed");
        let outcome = (*outcome_ref).clone();
        match outcome.unwrap() {
            Err(message) => assert!(
                message.contains("ffmpeg spool exited"),
                "unexpected spool outcome: {message}"
            ),
            Ok(()) => panic!("a spool against a 404 upstream must fail"),
        }
        // The job's guard removes its registry entry as the task
        // ends; give it a moment, then nothing may be left behind:
        // no temp output, no poisoned final file a later request
        // would serve as complete, no registry entry pinning the key.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!temp_path.exists(), "temp output left behind");
        assert!(!final_path.exists(), "failed spool published a file");
        assert!(
            !download_spools()
                .lock()
                .unwrap()
                .contains_key(&key),
            "registry entry left behind"
        );
    }

    #[tokio::test]
    async fn truncated_spool_is_rejected_and_leaves_no_file() {
        use super::{SpoolReady, download_spools, ensure_download_spool};

        // Like the progressive-path tests above, this spawns FFmpeg
        // (and validates with ffprobe); skip where they are absent.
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

        // Two seconds of real media, the same lavfi fixture the
        // download endpoint test generates.
        let dir = tempfile::tempdir().unwrap();
        let seg_path = dir
            .path()
            .join("seg0.ts");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=64x64:rate=5",
                "-an",
                "-c:v",
                "mpeg4",
                "-f",
                "mpegts",
            ])
            .arg(&seg_path)
            .status()
            .unwrap();
        assert!(status.success());

        // The spool's expected run time is a minute, but the input
        // ends after two seconds. FFmpeg exits 0 having written a
        // well-formed 2s file — the early-EOF shape a source with
        // overstated HLS segment durations produces live — so only
        // the duration validation can keep it from being published
        // as the complete download.
        let temp_path = dir
            .path()
            .join("short.mkv.part-test");
        let final_path = dir
            .path()
            .join("short.mkv");
        let params = crate::playback::engine::ProgressiveTranscodeParams {
            input_url: seg_path
                .to_string_lossy()
                .into_owned(),
            input_is_hls: false,
            container: "mkv".into(),
            video_codec: "copy".into(),
            audio_codec: "copy".into(),
            start_time_ticks: None,
            duration_ticks: Some(600_000_000),
            max_width: None,
            max_height: None,
            video_bitrate: None,
            audio_bitrate: None,
            audio_channels: None,
            audio_track: None,
            subtitle_track: None,
            burn_subtitle: false,
            subtitle_width: None,
            subtitle_height: None,
            encoding_preset: None,
            source_video_codec: None,
            source_audio_codec: None,
            source_frame_rate: None,
            hevc_copy_tag: None,
            accelerator: Box::new(crate::playback::hw_accel::NoAccel),
            source_video_range_type: None,
            enable_tonemapping: false,
            enable_vpp_tonemapping: false,
            tonemapping_algorithm: "hable".into(),
            tonemapping_desat: 0.0,
            tonemapping_peak: 0.0,
            allow_hevc_encoding: false,
            allow_av1_encoding: false,
            h264_crf: 23,
            normalize_audio_loudness: false,
            output_path: None,
            rw_timeout_us: None,
        };
        let key = format!("truncated-spool-test-{}", uuid::Uuid::new_v4());
        let ready = ensure_download_spool(
            key.clone(),
            params,
            temp_path.clone(),
            final_path.clone(),
            Some(60.0),
            None,
        )
        .unwrap();
        let SpoolReady::Running(path, mut rx) = ready else {
            panic!("expected a running spool");
        };
        assert_eq!(path, temp_path);
        let outcome_ref = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            rx.wait_for(|o| o.is_some()),
        )
        .await
        .expect("spool outcome timed out")
        .expect("spool watch channel closed");
        match (*outcome_ref)
            .clone()
            .unwrap()
        {
            Err(message) => assert!(
                message.contains("truncated"),
                "unexpected spool outcome: {message}"
            ),
            Ok(()) => panic!("a spool far short of its run time must fail"),
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!temp_path.exists(), "temp output left behind");
        assert!(!final_path.exists(), "truncated spool published a file");
        assert!(
            !download_spools()
                .lock()
                .unwrap()
                .contains_key(&key),
            "registry entry left behind"
        );
    }

    #[tokio::test]
    async fn direct_stream_without_play_session_uses_probe_fallback() {
        use crate::integration_test::seed_probe_fallback;

        let (server, guard, token) = authenticated_server().await;
        let fixture =
            seed_probe_fallback(&guard.0, &token, "playbackinfo-session", "h264").await;
        let (owner, rejected) = (&fixture.owner, &fixture.rejected);

        // Infuse omits PlaySessionId and DeviceId, and sends the rejected ID.
        let response = server
            .get(&format!(
                "/videos/{}/stream?MediaSourceId={}&Static=true",
                owner.id, rejected.id
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await;
        response.assert_status_ok();
        assert_eq!(response.text(), "fallback stream");
    }

    #[tokio::test]
    async fn stream_without_playback_info_skips_an_error_clip_release() {
        let upstream = httpmock::MockServer::start();
        let mut blocked = upstream.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/blocked");
            then.status(307)
                .header("Location", "/static/unavailable_for_legal_reasons.mp4");
        });
        for (path, body) in [
            ("/static/unavailable_for_legal_reasons.mp4", "error clip"),
            ("/release.mkv", "release"),
        ] {
            upstream.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(path);
                then.status(200)
                    .body(body);
            });
        }

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        // An episode with two releases in stored order.
        let item_with = async |imdb: &str, paths: [&str; 2]| {
            let episode = crate::integration_test::seed_episode_with(
                ctx,
                crate::db::ExternalIds {
                    imdb: crate::db::NonEmptyString::try_new(imdb.to_string()).ok(),
                    ..Default::default()
                },
            )
            .await;
            for (idx, path) in paths
                .into_iter()
                .enumerate()
            {
                let mut source = insert_test_source(ctx).await;
                source
                    .stream_info
                    .as_mut()
                    .unwrap()
                    .descriptor =
                    crate::stream::StreamDescriptor::http(upstream.url(path));
                source
                    .save(&ctx.db)
                    .await
                    .unwrap();
                sqlx::query("UPDATE media SET parent_id = ?, idx = ? WHERE id = ?")
                    .bind(episode.id)
                    .bind(idx as i64)
                    .bind(source.id)
                    .execute(&ctx.db)
                    .await
                    .unwrap();
            }
            // Fresh streams: no addon refresh, and both rows count as current.
            sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
                .bind(chrono::Utc::now().naive_utc() - chrono::Duration::seconds(30))
                .bind(episode.id)
                .execute(&ctx.db)
                .await
                .unwrap();
            episode.id
        };
        let stream = async |id: uuid::Uuid| {
            server
                .get(&format!("/videos/{id}/stream?Static=true"))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
                )
                .await
        };

        // The first release now resolves to the clip.
        let episode = item_with("tt0306414", ["/blocked", "/release.mkv"]).await;
        let response = stream(episode).await;
        response.assert_status_ok();
        assert_eq!(response.text(), "release");

        // The pick holds for later (Range) requests even once the first
        // release works again, so the client keeps getting the same file.
        blocked.delete();
        upstream.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/blocked");
            then.status(200)
                .body("first release");
        });
        let response = stream(episode).await;
        response.assert_status_ok();
        assert_eq!(response.text(), "release");

        // A release that doesn't answer the check in time, like a slow
        // debrid resolve, isn't gone and keeps its place.
        upstream.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/slow");
            then.status(200)
                .delay(std::time::Duration::from_secs(6))
                .body("slow release");
        });
        let episode = item_with("tt0000002", ["/slow", "/release.mkv"]).await;
        let response = stream(episode).await;
        response.assert_status_ok();
        assert_eq!(response.text(), "slow release");
    }

    /// An episode whose releases are `(path, cached)` in stored order, each
    /// from the debrid service `torbox`.
    async fn episode_with_debrid_releases(
        ctx: &crate::AppContext,
        upstream: &httpmock::MockServer,
        imdb: &str,
        releases: &[(&str, bool)],
    ) -> (uuid::Uuid, Vec<uuid::Uuid>) {
        let episode = crate::integration_test::seed_episode_with(
            ctx,
            crate::db::ExternalIds {
                imdb: crate::db::NonEmptyString::try_new(imdb.to_string()).ok(),
                ..Default::default()
            },
        )
        .await;
        let mut ids = Vec::new();
        for (idx, (path, cached)) in releases
            .iter()
            .enumerate()
        {
            let mut source = insert_test_source(ctx).await;
            let si = source
                .stream_info
                .as_mut()
                .unwrap();
            si.descriptor = crate::stream::StreamDescriptor::http(upstream.url(*path));
            si.service_id = Some("torbox".to_string());
            si.service_cached = Some(*cached);
            source
                .save(&ctx.db)
                .await
                .unwrap();
            sqlx::query("UPDATE media SET parent_id = ?, idx = ? WHERE id = ?")
                .bind(episode.id)
                .bind(idx as i64)
                .bind(source.id)
                .execute(&ctx.db)
                .await
                .unwrap();
            ids.push(source.id);
        }
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc() - chrono::Duration::seconds(30))
            .bind(episode.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        (episode.id, ids)
    }

    /// A user's `RemoteClientBitrateLimit` puts the release under it first, for
    /// PlaybackInfo and a download alike, on a device that sets no ceiling of
    /// its own. Zero is no limit.
    #[tokio::test]
    async fn a_user_bitrate_limit_picks_the_version_that_fits() {
        let upstream = httpmock::MockServer::start();
        for (path, body) in [("/heavy.mkv", "heavy"), ("/light.mkv", "light")] {
            upstream.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(path);
                then.status(200)
                    .body(body);
            });
        }

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let episode = async |imdb: &str| {
            let (episode, ids) = episode_with_debrid_releases(
                ctx,
                &upstream,
                imdb,
                &[("/heavy.mkv", true), ("/light.mkv", true)],
            )
            .await;
            for (id, bitrate) in ids
                .into_iter()
                .zip([50_000_000, 5_000_000])
            {
                let mut source = crate::db::Media::get_by_id(&ctx.db, &id)
                    .await
                    .unwrap()
                    .unwrap();
                if let Some(probe) = source
                    .probe_data
                    .as_mut()
                {
                    probe.bitrate = Some(bitrate);
                }
                source
                    .save(&ctx.db)
                    .await
                    .unwrap();
            }
            episode
        };
        let set_limit = async |limit: i64| {
            let mut user =
                crate::db::User::get_by_id(&ctx.db, &device_user(ctx, &token).await)
                    .await
                    .unwrap()
                    .unwrap();
            let mut policy = crate::api::UserPolicy::default();
            policy.remote_client_bitrate_limit = limit;
            user.policy = Some(sqlx::types::Json(policy));
            user.save(&ctx.db)
                .await
                .unwrap();
        };
        let ranked = async |id: uuid::Uuid| {
            let resp = server
                .post(&format!("/items/{id}/playbackinfo"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&json!({}))
                .await;
            resp.assert_status_ok();
            let body: serde_json::Value = resp.json();
            body["MediaSources"][0]["Bitrate"]
                .as_i64()
                .unwrap()
        };
        let download = async |id: uuid::Uuid| {
            let resp = server
                .get(&format!("/items/{id}/download"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await;
            resp.assert_status_ok();
            resp.text()
        };

        let playback = episode("tt0000011").await;
        set_limit(0).await;
        assert_eq!(
            ranked(playback).await,
            50_000_000,
            "no limit: the heavier leads"
        );
        assert_eq!(download(episode("tt0000012").await).await, "heavy");

        set_limit(8_000_000).await;
        assert_eq!(ranked(playback).await, 5_000_000);
        assert_eq!(download(episode("tt0000013").await).await, "light");
    }

    #[tokio::test]
    async fn download_without_playback_info_keeps_one_cached_release() {
        let upstream = httpmock::MockServer::start();
        let uncached = upstream.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/uncached.mkv");
            then.status(200)
                .body("uncached");
        });
        for (path, body) in [("/a.mkv", "cached a"), ("/b.mkv", "cached b")] {
            upstream.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(path);
                then.status(200)
                    .body(body);
            });
        }

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let (episode, ids) = episode_with_debrid_releases(
            ctx,
            &upstream,
            "tt0000003",
            &[("/uncached.mkv", false), ("/a.mkv", true), ("/b.mkv", true)],
        )
        .await;
        let download = async || {
            server
                .get(&format!("/items/{episode}/download"))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
                )
                .await
        };

        // The first cached release, ahead of the uncached one listed first,
        // which is never opened: that would add it to the debrid account.
        let response = download().await;
        response.assert_status_ok();
        assert_eq!(response.text(), "cached a");

        // A refresh that lists the other cached release first still gets the
        // same file.
        for (id, idx) in [(ids[2], 0), (ids[0], 1), (ids[1], 2)] {
            sqlx::query("UPDATE media SET idx = ? WHERE id = ?")
                .bind(idx)
                .bind(id)
                .execute(&ctx.db)
                .await
                .unwrap();
        }
        let response = download().await;
        response.assert_status_ok();
        assert_eq!(response.text(), "cached a");
        assert_eq!(uncached.hits(), 0);
    }

    /// A version picked in PlaybackInfo is what a later download of the item
    /// (no MediaSourceId, as jellyfin-web sends it) serves (#449).
    #[tokio::test]
    async fn download_serves_the_version_picked_in_playback_info() {
        let upstream = httpmock::MockServer::start();
        for (path, body) in [("/a.mkv", "cached a"), ("/b.mkv", "cached b")] {
            upstream.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path(path);
                then.status(200)
                    .body(body);
            });
        }

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let (episode, ids) = episode_with_debrid_releases(
            ctx,
            &upstream,
            "tt0000014",
            &[("/a.mkv", true), ("/b.mkv", true)],
        )
        .await;

        server
            .post(&format!("/items/{episode}/playbackinfo"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({ "MediaSourceId": ids[1].simple().to_string() }))
            .await
            .assert_status_ok();

        let response = server
            .get(&format!("/items/{episode}/download"))
            .add_header(http::header::AUTHORIZATION, auth)
            .await;
        response.assert_status_ok();
        assert_eq!(response.text(), "cached b");
    }

    #[tokio::test]
    async fn download_without_a_ready_release_answers_retry_later() {
        let upstream = httpmock::MockServer::start();
        let uncached = upstream.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/uncached.mkv");
            then.status(200)
                .body("uncached");
        });

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = auth_header_with_token(&token);
        let get = async |path: String| {
            server
                .get(&path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .expect_failure()
                .await
        };

        // Only an uncached release: a download is told to come back, and the
        // release is not opened.
        let (episode, _) = episode_with_debrid_releases(
            ctx,
            &upstream,
            "tt0000004",
            &[("/uncached.mkv", false)],
        )
        .await;
        let response = get(format!("/items/{episode}/download")).await;
        response.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response
                .headers()
                .get(http::header::RETRY_AFTER)
                .and_then(|v| v
                    .to_str()
                    .ok()),
            Some("60")
        );
        assert_eq!(uncached.hits(), 0);

        // No release at all: the same for a download, while a player still
        // gets the placeholder clip.
        let (episode, _) =
            episode_with_debrid_releases(ctx, &upstream, "tt0000005", &[]).await;
        get(format!("/items/{episode}/download"))
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);
        let response = server
            .get(&format!("/videos/{episode}/stream?Static=true"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        response.assert_status_ok();
        assert_eq!(
            response
                .as_bytes()
                .len(),
            super::NO_STREAMS_VIDEO.len()
        );
    }

    #[test]
    fn item_runtime_fills_missing_source_duration() {
        let mut source = crate::api::MediaSourceInfo::default();

        super::apply_item_runtime_fallback(&mut source, Some(142));

        assert_eq!(source.run_time_ticks, Some(1_420_000_000));
    }

    #[test]
    fn item_runtime_does_not_replace_probed_duration() {
        let mut source = crate::api::MediaSourceInfo {
            run_time_ticks: Some(900_000_000),
            ..Default::default()
        };

        super::apply_item_runtime_fallback(&mut source, Some(142));

        assert_eq!(source.run_time_ticks, Some(900_000_000));
    }

    #[test]
    fn parent_item_language_overrides_missing_or_stale_source_language() {
        assert_eq!(
            super::playback_original_language(Some("en".to_string()), None),
            Some("en".to_string())
        );
        assert_eq!(
            super::playback_original_language(
                Some("en".to_string()),
                Some("ru".to_string())
            ),
            Some("en".to_string())
        );
        assert_eq!(
            super::playback_original_language(None, Some("fr".to_string())),
            Some("fr".to_string())
        );
    }

    #[tokio::test]
    async fn http_redirect_stream_issues_302_to_source_url() {
        use crate::{addons::addon::Addon, stream};
        use chrono::Utc;
        use remux_sdks::{remux::AddonPresetRef, stremio::ResourceType};
        use uuid::Uuid;

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let now = Utc::now().naive_utc();
        let addon_id = Uuid::new_v4();
        let stream_url = "https://cdn.example.com/movie.mp4";

        // Insert an addon with http_redirect_stream enabled.
        // The Stremio preset accepts any valid URL; the manifest fetch will fail but
        // the addon still lands in the runtime (failure is just warned about).
        let addon = Addon {
            id: addon_id,
            name: "redirect-test-addon".to_string(),
            preset: AddonPresetRef {
                kind: "stremio".to_string(),
                config: serde_json::json!({
                    "manifest_url": "https://example.com/addon/manifest.json"
                })
                .into(),
            },
            resources: vec![ResourceType::Stream],
            types: None,
            enabled: true,
            priority: 0,
            system: false,
            is_default: false,
            http_redirect_stream: true,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
            created_at: now,
            updated_at: now,
        };
        addon
            .insert(&ctx.db)
            .await
            .unwrap();

        // Reload the in-memory addon list so our new addon is visible to handlers.
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();

        // Insert a media whose stream descriptor points at an HTTP URL and is
        // tagged with the addon that produced it.
        let mut media = crate::db::Media {
            title: "Redirect Test".to_string(),
            kind: crate::db::MediaKind::Stream,
            stream_info: Some(stream::StreamInfo {
                descriptor: stream::StreamDescriptor::http(stream_url),
                addon_id: Some(addon_id),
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

        // Expect a 3xx so axum-test doesn't reject it as non-2xx.
        let resp = server
            .get(&format!("/videos/{}/stream", media.id))
            .add_query_params([("Static", "true"), ("ApiKey", &token)])
            .expect_failure()
            .await;

        resp.assert_status(StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            resp.header("location"),
            stream_url,
            "redirect Location must point directly to the source stream URL"
        );
    }

    /// A stream of an addon with `http_redirect_stream` on, for the redirect
    /// tests. Returns the stream's id.
    async fn redirect_addon_stream(
        ctx: &crate::AppContext,
        descriptor: crate::stream::StreamDescriptor,
    ) -> uuid::Uuid {
        use crate::{addons::addon::Addon, stream};
        use chrono::Utc;
        use remux_sdks::{remux::AddonPresetRef, stremio::ResourceType};
        use uuid::Uuid;

        let now = Utc::now().naive_utc();
        let addon_id = Uuid::new_v4();
        Addon {
            id: addon_id,
            name: format!("redirect-test-addon-{addon_id}"),
            preset: AddonPresetRef {
                kind: "stremio".to_string(),
                config: serde_json::json!({
                    "manifest_url": "https://example.com/addon/manifest.json"
                })
                .into(),
            },
            resources: vec![ResourceType::Stream],
            types: None,
            enabled: true,
            priority: 0,
            system: false,
            is_default: false,
            http_redirect_stream: true,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
            created_at: now,
            updated_at: now,
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        ctx.addons
            .reload(&ctx.db, &ctx.config)
            .await
            .unwrap();

        let mut media = crate::db::Media {
            title: "Redirect Test".to_string(),
            kind: crate::db::MediaKind::Stream,
            stream_info: Some(stream::StreamInfo {
                descriptor,
                addon_id: Some(addon_id),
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
        media.id
    }

    /// A stream URL whose host is only reachable from remux's own network
    /// (here, a bare Docker-style hostname) must never be handed to the
    /// client as a redirect target, even with `http_redirect_stream` enabled —
    /// it falls back to proxying instead.
    #[tokio::test]
    async fn http_redirect_stream_skips_redirect_for_internal_host() {
        let (server, guard, token) = authenticated_server().await;
        let id = redirect_addon_stream(
            &guard.0,
            crate::stream::StreamDescriptor::http(
                "http://internal-addon-service:1234/movie.mp4",
            ),
        )
        .await;

        let resp = server
            .get(&format!("/videos/{id}/stream"))
            .add_query_params([("Static", "true"), ("ApiKey", &token)])
            .expect_failure()
            .await;

        assert_ne!(
            resp.status_code(),
            StatusCode::TEMPORARY_REDIRECT,
            "must not redirect a client to an internal-only host"
        );
    }

    /// A stream whose addon asks for request headers is relayed, not
    /// redirected: the client can't send those headers, so the origin would
    /// refuse it. The host is public but doesn't resolve (`.example`), so the
    /// relay fails without leaving the machine.
    #[tokio::test]
    async fn http_redirect_stream_skips_redirect_when_request_headers_are_needed() {
        let (server, guard, token) = authenticated_server().await;
        let id = redirect_addon_stream(
            &guard.0,
            crate::stream::StreamDescriptor::Http {
                url: "https://cdn.remux-test.example/movie.mp4".to_string(),
                request_headers: [(
                    "Referer".to_string(),
                    "https://addon.remux-test.example/".to_string(),
                )]
                .into(),
                response_headers: Default::default(),
            },
        )
        .await;

        let resp = server
            .get(&format!("/videos/{id}/stream"))
            .add_query_params([("Static", "true"), ("ApiKey", &token)])
            .expect_failure()
            .await;

        assert_ne!(
            resp.status_code(),
            StatusCode::TEMPORARY_REDIRECT,
            "must not redirect a client to a stream that needs request headers"
        );
    }

    #[tokio::test]
    async fn test_playback_start() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "VolumeLevel": 100,
                "IsMuted": false,
                "IsPaused": false,
                "RepeatMode": "RepeatNone",
                "MaxStreamingBitrate": 3000000,
                "PositionTicks": 0,
                "PlayMethod": "DirectPlay",
                "PlaySessionId": "test-session-001",
                "MediaSourceId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "CanSeek": true,
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "NowPlayingQueue": [
                    {
                        "Id": "80ce1832bb797ffafaf65059b8b3dc9e",
                        "PlaylistItemId": "playlistItem0"
                    }
                ]
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_playback_start_minimal_payload() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Clients may send very minimal payloads
        let resp = server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": "test-session-minimal"
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_playback_progress() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Start playback first
        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": "test-session-progress",
                "PositionTicks": 0
            }))
            .await;

        // Report progress
        let resp = server
            .post("/sessions/playing/progress")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": "test-session-progress",
                "PositionTicks": 300000000,
                "IsPaused": false,
                "IsMuted": false,
                "VolumeLevel": 80,
                "AudioStreamIndex": 1,
                "SubtitleStreamIndex": 0
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_playback_stopped() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Start playback
        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": "test-session-stop",
                "PositionTicks": 0
            }))
            .await;

        // Stop playback
        let resp = server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": "test-session-stop",
                "PositionTicks": 500000000
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn playback_stop_notifies_clients_that_user_data_changed() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;
        let play_session_id = "test-user-data-changed";
        let mut events = guard
            .0
            .ws_tx
            .subscribe();

        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id,
                "PlaySessionId": play_session_id,
                "PositionTicks": 0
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
                "ItemId": media.id,
                "PlaySessionId": play_session_id,
                "PositionTicks": 30_000_000i64
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let changed_item_id =
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if let crate::ws::WsEvent::UserDataChanged { item_id, .. } = events
                        .recv()
                        .await
                        .unwrap()
                    {
                        break item_id;
                    }
                }
            })
            .await
            .expect("playback stop should broadcast UserDataChanged");

        assert_eq!(changed_item_id, media.id);
    }

    #[tokio::test]
    async fn test_playback_full_lifecycle() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let psid = "test-session-lifecycle";

        // 1. Start
        let resp = server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": psid,
                "PositionTicks": 0,
                "CanSeek": true,
                "PlayMethod": "DirectPlay"
            }))
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);

        // 2. Progress updates
        for ticks in [100_000_000i64, 200_000_000, 500_000_000] {
            let resp = server
                .post("/sessions/playing/progress")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .json(&json!({
                    "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                    "PlaySessionId": psid,
                    "PositionTicks": ticks,
                    "IsPaused": false,
                    "IsMuted": false
                }))
                .await;
            resp.assert_status(StatusCode::NO_CONTENT);
        }

        // 3. Ping
        let resp = server
            .post(&format!("/sessions/playing/ping?PlaySessionId={}", psid))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);

        // 4. Stop
        let resp = server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": psid,
                "PositionTicks": 600_000_000i64
            }))
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_ping_session() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .post("/sessions/playing/ping?PlaySessionId=some-session-id")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_playback_progress_without_start_is_noop() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Progress with non-existent session should still return 204
        let resp = server
            .post("/sessions/playing/progress")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": "nonexistent-session",
                "PositionTicks": 100000000
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_playback_stopped_without_start_is_noop() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": "nonexistent-session",
                "PositionTicks": 100000000
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    /// A progressive FFmpeg stream has no HLS job, so `/Sessions` builds its
    /// `TranscodingInfo` from what the endpoint recorded. jellyfin-web labels
    /// the session from it, reading a missing `VideoCodec` as audio-only: a
    /// re-encoded video with copied audio must name its codec, or it shows as
    /// "Remuxing".
    #[tokio::test]
    async fn test_sessions_progressive_video_transcode_is_not_labelled_remux() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let play_session_id = "progressive-video-transcode";

        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": play_session_id,
                "PlayMethod": "Transcode"
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        // What the progressive endpoint records for VideoCodec=h264&AudioCodec=copy.
        guard
            .0
            .sessions
            .record_server_play_method(
                play_session_id,
                crate::playback_session::ServedPlayback::Ffmpeg {
                    video: crate::playback_session::FfmpegTrack::new(
                        &"h264".into(),
                        Some("hevc"),
                    ),
                    audio: crate::playback_session::FfmpegTrack::new(
                        &"copy".into(),
                        Some("aac"),
                    ),
                    progress: None,
                },
            );

        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        let session = &sessions[0];
        assert_eq!(
            session
                .play_state
                .as_ref()
                .and_then(|ps| ps
                    .play_method
                    .clone()),
            Some("Transcode".to_string())
        );
        let info = session
            .transcoding_info
            .as_ref()
            .expect("a progressive FFmpeg stream must carry TranscodingInfo");
        assert!(!info.is_video_direct);
        assert!(info.is_audio_direct);
        assert_eq!(
            info.video_codec
                .as_deref(),
            Some("h264")
        );
        assert_eq!(
            info.audio_codec
                .as_deref(),
            Some("aac")
        );
    }

    #[tokio::test]
    async fn test_sessions_progressive_transcode_reports_live_progress_and_metadata() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let play_session_id = "progressive-live-progress";

        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": play_session_id,
                "PlayMethod": "Transcode"
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let progress =
            std::sync::Arc::new(crate::playback_session::ProgressiveProgress::new(
                600_i64 * 10_000_000,
                0,
                "mp4",
                Some(4_192_000),
                Some(1920),
                Some(1080),
                Some(2),
                Some("nvenc".to_string()),
            ));
        progress.update_from_progress_line("out_time_us=300000000");
        progress.update_from_progress_line("fps=59.94");

        guard
            .0
            .sessions
            .record_server_play_method(
                play_session_id,
                crate::playback_session::ServedPlayback::Ffmpeg {
                    video: crate::playback_session::FfmpegTrack::new(
                        &"h264".into(),
                        Some("hevc"),
                    ),
                    audio: crate::playback_session::FfmpegTrack::new(
                        &"aac".into(),
                        Some("eac3"),
                    ),
                    progress: Some(progress),
                },
            );

        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        let info = sessions[0]
            .transcoding_info
            .as_ref()
            .expect("progressive FFmpeg stream must carry TranscodingInfo");
        assert_eq!(info.completion_percentage, Some(50.0));
        assert_eq!(
            info.container
                .as_deref(),
            Some("mp4")
        );
        assert_eq!(info.bitrate, Some(4_192_000));
        assert_eq!(info.framerate, Some(59.94_f32));
        assert_eq!(info.width, Some(1920));
        assert_eq!(info.height, Some(1080));
        assert_eq!(info.audio_channels, Some(2));
        assert_eq!(
            info.hardware_acceleration_type
                .as_deref(),
            Some("nvenc")
        );
    }

    /// DirectPlay clients (e.g. Plezy) omit PlaySessionId from progress/stopped
    /// reports. The server must fall back to the active session for the device.
    #[tokio::test]
    async fn test_progress_and_stopped_without_play_session_id() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Start — no PlaySessionId (server generates one internally)
        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PositionTicks": 0,
                "CanSeek": true,
                "PlayMethod": "DirectPlay"
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // Progress — no PlaySessionId; device-based fallback must find the session
        server
            .post("/sessions/playing/progress")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PositionTicks": 300_000_000i64,
                "IsPaused": false,
                "IsMuted": false
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // Sessions endpoint must reflect the updated position
        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        let position = sessions[0]
            .play_state
            .as_ref()
            .and_then(|ps| ps.position_ticks);
        assert_eq!(
            position,
            Some(300_000_000),
            "position_ticks must be updated via device fallback"
        );

        // Stopped — also no PlaySessionId
        server
            .post("/sessions/playing/stopped")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PositionTicks": 600_000_000i64
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // Session must be gone after stop
        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        assert!(
            sessions[0]
                .now_playing_item
                .is_none(),
            "session must have no now_playing_item after stop"
        );
    }

    #[tokio::test]
    async fn test_get_sessions_empty() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        // One device session exists from the authentication step
        assert_eq!(sessions.len(), 1);
    }

    #[tokio::test]
    async fn test_get_sessions_with_active_session() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Start a playback session
        let psid = "test-session-get";
        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": psid,
                "PositionTicks": 0
            }))
            .await;

        // Get all sessions
        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        assert_eq!(sessions.len(), 1);
        // id is the device id from the auth header, not the play session id
        assert_eq!(sessions[0].id, Some("test-device".to_string()));
        // now_playing_item is populated for the active playback session
        assert!(
            sessions[0]
                .now_playing_item
                .is_some()
        );
    }

    #[tokio::test]
    async fn test_get_sessions_refreshes_device_metadata_from_auth_header() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = format!(
            "MediaBrowser Client=\"Jellyfin Web\", Device=\"Chrome Laptop\", DeviceId=\"test-device\", Version=\"10.11.0\", Token=\"{}\"",
            token
        );

        let resp = server
            .get("/sessions")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let sessions: Vec<crate::api::SessionInfoDto> = resp.json();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0]
                .device_name
                .as_deref(),
            Some("Chrome Laptop")
        );
        assert_eq!(
            sessions[0]
                .client
                .as_deref(),
            Some("Jellyfin Web")
        );
        assert_eq!(
            sessions[0]
                .application_version
                .as_deref(),
            Some("10.11.0")
        );
    }

    #[tokio::test]
    async fn test_playbackinfo_requires_auth() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();
        let fake_id = uuid::Uuid::new_v4();

        server
            .post(&format!("/items/{}/playbackinfo", fake_id))
            .expect_failure()
            .json(&json!({}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_playbackinfo_not_found() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let fake_id = uuid::Uuid::new_v4();

        server
            .post(&format!("/items/{}/playbackinfo", fake_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .json(&json!({}))
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    /// Without a device profile the server defaults to direct play.
    #[tokio::test]
    async fn test_playbackinfo_no_profile_returns_direct_play() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        // When no MediaSourceId is given, the first source Id must equal the item id
        // so Android TV and other clients can resolve the stream from the path parameter.
        resp.assert_json_contains(&json!({
            "MediaSources": [{
                "Id": media.id.simple().to_string(),
                "SupportsTranscoding": true,
                "SupportsDirectPlay": true,
            }]
        }));
    }

    /// Jellyfin for Android sends `"MediaSourceId": ""` when nothing was
    /// picked, which is every Play (#893). That is an unset id, not a 422.
    #[tokio::test]
    async fn an_empty_media_source_id_plays_the_item() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MediaSourceId": "", "MaxStreamingBitrate": 17337461 }))
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "MediaSources": [{ "Id": media.id.simple().to_string() }]
        }));
    }

    /// A series has no media of its own, as in Jellyfin: its streams are never
    /// looked up by the series' id, which can match another show (#892).
    #[tokio::test]
    async fn a_series_has_no_streams_of_its_own() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let now = chrono::Utc::now().naive_utc();
        let mut series = crate::db::Media {
            title: "Spider-Man".to_string(),
            kind: crate::db::MediaKind::Series,
            external_ids: crate::db::ExternalIds {
                imdb: Some(
                    crate::db::NonEmptyString::try_new("tt0112175".to_string())
                        .unwrap(),
                ),
                ..Default::default()
            },
            // A stream the series must not hand out.
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture.mp4".into(),
                ),
                ..Default::default()
            }),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        series
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        let resp = server
            .post(&format!("/items/{}/playbackinfo", series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let sources = body["MediaSources"]
            .as_array()
            .unwrap();
        assert_eq!(sources.len(), 1, "{body}");
        assert_eq!(sources[0]["Path"], "/videos/no-streams", "{body}");
    }

    /// A trailer row plays its own URL, like a source that is its own item.
    #[tokio::test]
    async fn a_trailer_plays_its_own_url() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let trailer = crate::integration_test::insert_test_source_of_kind(
            &guard.0,
            crate::db::MediaKind::Trailer,
        )
        .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", trailer.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "MediaSources": [{
                "Id": trailer.id.simple().to_string(),
                "SupportsDirectPlay": true,
            }]
        }));
    }

    /// A client that changes audio track mid-playback asks PlaybackInfo again
    /// with the item id (the id auto-play handed out for source 0). That must
    /// stay on the release being played, not rank the releases anew, or the
    /// track index chosen for the old release lands on another language.
    #[tokio::test]
    async fn playbackinfo_during_playback_stays_on_the_playing_release() {
        use crate::{
            integration_test::{auth_header_with_token, seed_movie},
            services::stream_service::{StreamService, StreamServiceConfig},
        };

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let owner = seed_movie(ctx).await;
        let now = chrono::Utc::now().naive_utc();
        let mut releases = vec![];
        for name in ["first", "second"] {
            let template = insert_test_source(ctx).await;
            let mut release = crate::db::Media {
                title: name.to_string(),
                kind: crate::db::MediaKind::Stream,
                parent_id: Some(owner.id),
                stream_info: template.stream_info,
                probe_data: template.probe_data,
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            release
                .save(&ctx.db)
                .await
                .unwrap();
            releases.push(release);
        }
        // Already refreshed, so no refresh drops the releases as stale.
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(chrono::Utc::now().naive_utc() - chrono::Duration::seconds(5))
            .bind(owner.id)
            .execute(&ctx.db)
            .await
            .unwrap();
        // The release playing is the one that does not rank first.
        let playing = releases
            .iter()
            .map(|r| r.id)
            .max()
            .unwrap();
        let device = crate::db::auth::Device::get_by_access_token(&ctx.db, &token)
            .await
            .unwrap()
            .unwrap();
        StreamService::new(StreamServiceConfig {
            ctx: ctx.clone(),
            item_id: owner.id,
            requested_id: None,
            show_ungrouped: true,
            stream_filter: None,
            user_id: Some(device.user_id),
        })
        .save_selected_stream("running", &device.id, false, playing, playing);

        let ask = async || {
            let resp = server
                .post(&format!(
                    "/items/{}/playbackinfo?MediaSourceId={}&AudioStreamIndex=1",
                    owner.id, owner.id
                ))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&json!({}))
                .await;
            resp.assert_status_ok();
            let body: serde_json::Value = resp.json();
            let ids = body["MediaSources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| {
                    s["Id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect::<Vec<_>>();
            (
                ids,
                body["PlaySessionId"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        };

        assert_eq!(
            ask()
                .await
                .0[0],
            owner
                .id
                .simple()
                .to_string(),
            "nothing is playing: auto-play lists the best release under the item id"
        );

        server
            .post("/sessions/playing")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({
                "ItemId": owner.id.simple().to_string(),
                "PlaySessionId": "running",
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let playing_ids = vec![
            playing
                .simple()
                .to_string(),
        ];
        let (ids, next_session) = ask().await;
        assert_eq!(ids, playing_ids, "playback is running: stay on its release");

        // The client starts the session the answer named; a second switch
        // (by item id again, or without any id) must still stay on it.
        server
            .post("/sessions/playing")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({
                "ItemId": owner.id.simple().to_string(),
                "PlaySessionId": next_session,
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            ask()
                .await
                .0,
            playing_ids,
            "the restarted session keeps the release too"
        );

        server
            .post("/sessions/playing/stopped")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({
                "ItemId": owner.id.simple().to_string(),
                "PlaySessionId": next_session,
            }))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            ask()
                .await
                .0
                .len(),
            2,
            "playback ended: a fresh play ranks anew"
        );
    }

    /// Switching audio (and subtitles) while watching one title is remembered
    /// as a language, and the next title starts with it — whatever release it
    /// plays and wherever that language sits in its track list.
    #[tokio::test]
    async fn a_chosen_track_language_carries_over_to_the_next_title() {
        use remux_sdks::remux::{MediaStream, MediaStreamType};

        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let now = chrono::Utc::now().naive_utc();

        // One movie with a single release, audio tracks in the given order.
        let movie_with = async |title: &str, imdb: &str, languages: [&str; 2]| {
            let mut movie = crate::db::Media {
                title: title.to_string(),
                external_ids: crate::db::ExternalIds {
                    imdb: crate::db::NonEmptyString::try_new(imdb.to_string()).ok(),
                    ..Default::default()
                },
                kind: crate::db::MediaKind::Movie,
                runtime: Some(7200),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            movie
                .save(&ctx.db)
                .await
                .unwrap();
            sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
                .bind(now - chrono::Duration::seconds(5))
                .bind(movie.id)
                .execute(&ctx.db)
                .await
                .unwrap();
            let template = insert_test_source(ctx).await;
            let mut probe = template
                .probe_data
                .clone()
                .unwrap();
            probe
                .media_streams
                .truncate(1);
            for (offset, language) in languages
                .iter()
                .enumerate()
            {
                probe
                    .media_streams
                    .push(MediaStream {
                        codec: Some("aac".to_string()),
                        type_: MediaStreamType::Audio,
                        index: 1 + offset as i64,
                        language: Some(language.to_string()),
                        ..Default::default()
                    });
            }
            let mut release = crate::db::Media {
                title: format!("{title} release"),
                kind: crate::db::MediaKind::Stream,
                parent_id: Some(movie.id),
                stream_info: template.stream_info,
                probe_data: Some(probe),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            release
                .save(&ctx.db)
                .await
                .unwrap();
            movie
        };
        let first = movie_with("First", "tt0000001", ["eng", "fra"]).await;
        // The same two languages, the other way round.
        let second = movie_with("Second", "tt0000002", ["fra", "eng"]).await;

        let playback_info = async |movie: &crate::db::Media| {
            let resp = server
                .post(&format!(
                    "/items/{}/playbackinfo?UserId={}",
                    movie.id, "ignored"
                ))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&json!({}))
                .await;
            resp.assert_status_ok();
            resp.json::<serde_json::Value>()
        };

        let info = playback_info(&first).await;
        assert_eq!(
            info["MediaSources"][0]["DefaultAudioStreamIndex"],
            json!(1),
            "nothing remembered and no preference: the first audio track"
        );
        let psid = info["PlaySessionId"]
            .as_str()
            .unwrap();

        let report = |path: &'static str, audio: i64| {
            let body = json!({
                "ItemId": first.id.simple().to_string(),
                "PlaySessionId": psid,
                "AudioStreamIndex": audio,
                "SubtitleStreamIndex": -1,
            });
            let request = server
                .post(path)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&body);
            async move {
                request
                    .await
                    .assert_status(StatusCode::NO_CONTENT)
            }
        };
        report("/sessions/playing", 1).await;
        // The client repeating the track it started on is not a choice.
        report("/sessions/playing/progress", 1).await;
        let remembered = async || {
            crate::db::UserMediaState::remembered_languages(
                &ctx.db,
                &device_user(ctx, &token).await,
                &second.id,
            )
            .await
        };
        assert_eq!(
            remembered()
                .await
                .audio,
            None
        );

        // Switching to French while watching is.
        report("/sessions/playing/progress", 2).await;
        assert_eq!(
            remembered()
                .await
                .audio
                .as_deref(),
            Some("fr")
        );

        let info = playback_info(&second).await;
        assert_eq!(
            info["MediaSources"][0]["DefaultAudioStreamIndex"],
            json!(1),
            "French is the first track of the other title's release"
        );
    }

    #[tokio::test]
    async fn test_playbackinfo_minimal() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "DeviceProfile": {
                    "DirectPlayProfiles": [
                        { "Type": "Video", "Container": "*", "VideoCodec": "*", "AudioCodec": "*" }
                    ],
                    "TranscodingProfiles": [],
                    "CodecProfiles": []
                },
                "EnableDirectPlay": true,
                "EnableTranscoding": false
            }))
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "MediaSources": [{
                "Id": media.id.simple().to_string(),
                "Container": "mp4",
                "RunTimeTicks": 100000000,
                "SupportsDirectPlay": true,
                "SupportsTranscoding": true
            }]
        }));
        // Sanity-check bitrate is probed and non-zero (exact value varies by probe).
        let body: serde_json::Value = resp.json();
        assert!(
            body["MediaSources"][0]["Bitrate"]
                .as_i64()
                .unwrap_or(0)
                > 0
        );
    }

    /// A device profile that supports direct play causes the endpoint to return a direct-play response.
    #[tokio::test]
    async fn test_playbackinfo_direct_play_profile() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "DeviceProfile": {
                    "DirectPlayProfiles": [
                        { "Type": "Video", "Container": "*", "VideoCodec": "*", "AudioCodec": "*" }
                    ],
                    "TranscodingProfiles": [],
                    "CodecProfiles": []
                },
                "EnableDirectPlay": true,
                "EnableTranscoding": false
            }))
            .await;

        resp.assert_status_ok();
        // SupportsTranscoding is always true so the client can re-request for subtitle burn-in.
        // No MediaSourceId in request → source Id must equal the item id.
        resp.assert_json_contains(&json!({
            "MediaSources": [{
                "Id": media.id.simple().to_string(),
                "SupportsDirectPlay": true,
                "SupportsTranscoding": true,
            }]
        }));
    }

    /// When `MaxStreamingBitrate` is present the transcoding URL must include it
    /// so the HLS handler can cap the video bitrate accordingly.
    #[tokio::test]
    async fn test_playbackinfo_max_streaming_bitrate_in_url() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;
        let max_bitrate: i64 = 1_000_000;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MaxStreamingBitrate": max_bitrate }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let url = body["MediaSources"][0]["TranscodingUrl"]
            .as_str()
            .expect("TranscodingUrl should be present");
        assert!(
            url.contains(&format!("MaxStreamingBitrate={}", max_bitrate)),
            "TranscodingUrl should contain MaxStreamingBitrate: {}",
            url
        );
    }

    /// The session token is carried in the URL the client is told to fetch, so
    /// it has to be the real one. It is wrapped in a `Secret`, which only ever
    /// prints as `<redacted>`.
    #[tokio::test]
    async fn test_playbackinfo_transcoding_url_carries_the_real_token() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MaxStreamingBitrate": 1_000_000 }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let url = body["MediaSources"][0]["TranscodingUrl"]
            .as_str()
            .expect("TranscodingUrl should be present");
        assert!(
            url.contains(&format!("ApiKey={}", token)),
            "TranscodingUrl should carry the session token: {}",
            url
        );
        // Subtitle delivery URLs and any other URL in the body carry it too.
        assert_api_keys_are_real(&body, &token);
    }

    /// An external subtitle is delivered by URL, and that URL is built apart
    /// from the transcode one.
    #[tokio::test]
    async fn test_playbackinfo_subtitle_delivery_url_carries_the_real_token() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source_with_external_subtitle(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MaxStreamingBitrate": 1_000_000 }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let delivery = body["MediaSources"][0]["MediaStreams"]
            .as_array()
            .expect("media streams")
            .iter()
            .find_map(|s| s["DeliveryUrl"].as_str())
            .expect("an external subtitle is delivered by URL");
        assert!(
            delivery.contains(&format!("ApiKey={}", token)),
            "subtitle delivery URL should carry the session token: {delivery}"
        );
        assert_api_keys_are_real(&body, &token);
    }

    /// Live TV takes its own branch and builds its own URL.
    #[tokio::test]
    async fn test_playbackinfo_live_url_carries_the_real_token() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media =
            insert_test_source_of_kind(&guard.0, crate::db::MediaKind::TvChannel).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MaxStreamingBitrate": 1_000_000 }))
            .await;

        resp.assert_status_ok();
        assert_api_keys_are_real(&resp.json::<serde_json::Value>(), &token);
    }

    /// The audio redirect hands the client a URL it must fetch with the token
    /// already in it, so a redacted one 401s on the very next request.
    #[tokio::test]
    async fn test_audio_universal_redirect_carries_the_real_token() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media =
            insert_test_source_of_kind(&guard.0, crate::db::MediaKind::Track).await;

        let resp = server
            .get(&format!("/audio/{}/universal", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .expect_failure()
            .await;

        resp.assert_status(StatusCode::TEMPORARY_REDIRECT);
        let location = resp
            .header("location")
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            location.contains(&format!("ApiKey={}", token)),
            "redirect should carry the session token: {location}"
        );
    }

    /// The effective bitrate is the minimum of the per-request value and the
    /// device-profile value. Both should appear in the transcoding URL.
    #[tokio::test]
    async fn test_playbackinfo_effective_bitrate_is_minimum() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        // Query says 8 Mbps, profile says 4 Mbps → effective should be 4 Mbps.
        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "MaxStreamingBitrate": 8_000_000i64,
                "DeviceProfile": {
                    "MaxStreamingBitrate": 4_000_000i64,
                    "DirectPlayProfiles": [],
                    "TranscodingProfiles": [],
                    "CodecProfiles": []
                }
            }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let url = body["MediaSources"][0]["TranscodingUrl"]
            .as_str()
            .expect("TranscodingUrl should be present");
        assert!(
            url.contains("MaxStreamingBitrate=4000000"),
            "effective bitrate should be 4 Mbps (minimum): {}",
            url
        );
    }

    /// Streamyfin's live TV playback sends `maxStreamingBitrate` (and other
    /// fields) as query-string params on the POST, with only `deviceProfile`
    /// in the body — the same split Jellyfin's own obsolete `[FromQuery]`
    /// params support on this endpoint. The device profile alone declares an
    /// effectively unbounded bitrate (Streamyfin's real profile does this),
    /// so the query param must not be silently dropped.
    #[tokio::test]
    async fn test_playbackinfo_query_param_bitrate_applies_for_live_tv() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media =
            insert_test_source_of_kind(&guard.0, crate::db::MediaKind::TvChannel).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params([("maxStreamingBitrate", "2000000")])
            .json(&json!({
                "DeviceProfile": {
                    "MaxStreamingBitrate": 999_999_999i64,
                    "DirectPlayProfiles": [],
                    "TranscodingProfiles": [],
                    "CodecProfiles": []
                }
            }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let url = body["MediaSources"][0]["TranscodingUrl"]
            .as_str()
            .expect("TranscodingUrl should be present");
        assert!(
            url.contains("MaxStreamingBitrate=2000000"),
            "query-param bitrate must not be dropped in favour of the profile's: {}",
            url
        );
    }

    /// A camelCase body (as Streamyfin/MPV send it) with a 2 Mbps cap must force a
    /// transcode of an 8 Mbps source even when the profile declares an
    /// effectively unbounded bitrate and can direct play the container/codecs.
    #[tokio::test]
    async fn test_playbackinfo_camelcase_body_cap_forces_transcode() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "deviceProfile": {
                    "Name": "1. MPV",
                    "MaxStaticBitrate": 999_999_999i64,
                    "MaxStreamingBitrate": 999_999_999i64,
                    "CodecProfiles": [],
                    "DirectPlayProfiles": [{
                        "Type": "Video",
                        "Container": "mp4,mkv",
                        "VideoCodec": "h264,hevc",
                        "AudioCodec": "aac,mp3"
                    }],
                    "TranscodingProfiles": [{
                        "Type": "Video",
                        "Context": "Streaming",
                        "Protocol": "hls",
                        "Container": "ts",
                        "VideoCodec": "h264,hevc",
                        "AudioCodec": "aac,mp3,ac3,dts",
                        "MaxAudioChannels": "6"
                    }],
                    "SubtitleProfiles": []
                },
                "isPlayback": true,
                "autoOpenLiveStream": true,
                "maxStreamingBitrate": 2_000_000i64,
                "audioStreamIndex": 0
            }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let source = &body["MediaSources"][0];
        assert_eq!(source["SupportsDirectPlay"], false, "{source}");
        assert_eq!(source["SupportsDirectStream"], false, "{source}");
        let url = source["TranscodingUrl"]
            .as_str()
            .expect("TranscodingUrl should be present");
        assert!(url.contains("MaxStreamingBitrate=2000000"), "{url}");
    }

    /// The Remux web client's profile: it direct plays mp4/mov/webm/mkv and
    /// asks for HLS in TS segments when it has to transcode.
    fn web_client_profile() -> serde_json::Value {
        json!({
            "Name": "Remux Web",
            "MaxStreamingBitrate": 120_000_000i64,
            "DirectPlayProfiles": [
                {
                    "Type": "Video",
                    "Container": "mp4,m4v,mov",
                    "VideoCodec": "h264,hevc,av1,vp9",
                    "AudioCodec": "aac,mp3,opus,flac,ac3,eac3"
                },
                {
                    "Type": "Video",
                    "Container": "webm",
                    "VideoCodec": "vp8,vp9,av1",
                    "AudioCodec": "opus,vorbis"
                },
                {
                    "Type": "Video",
                    "Container": "mkv",
                    "VideoCodec": "h264,hevc,av1,vp9",
                    "AudioCodec": "aac,mp3,opus,flac,ac3,eac3"
                }
            ],
            "TranscodingProfiles": [{
                "Type": "Video",
                "Context": "Streaming",
                "Protocol": "hls",
                "Container": "ts",
                "VideoCodec": "h264",
                "AudioCodec": "aac"
            }],
            "CodecProfiles": [],
            "SubtitleProfiles": []
        })
    }

    async fn playback_info(
        server: &axum_test::TestServer,
        token: &str,
        item_id: uuid::Uuid,
        profile: serde_json::Value,
    ) -> serde_json::Value {
        server
            .post(&format!("/items/{item_id}/playbackinfo"))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(token)).unwrap(),
            )
            .json(&json!({ "DeviceProfile": profile }))
            .await
            .json::<serde_json::Value>()
    }

    /// A raw MPEG-TS stream is not an HLS playlist. The web client's transcoding
    /// container is "ts" (HLS segments), which used to match a live source in
    /// "ts" and turn the copy-copy remux into a "direct play" of the raw
    /// stream, one a browser cannot play and the device's direct-play
    /// profiles do not list.
    #[tokio::test]
    async fn live_ts_source_is_not_direct_played_by_a_browser() {
        let (server, guard, token) = authenticated_server().await;
        let media = crate::integration_test::insert_test_source_with_container(
            &guard.0,
            crate::db::MediaKind::TvChannel,
            VideoContainer::Ts,
        )
        .await;

        let body = playback_info(&server, &token, media.id, web_client_profile()).await;
        let source = &body["MediaSources"][0];
        assert_eq!(source["SupportsDirectPlay"], false, "{source}");
        assert!(
            source["TranscodingUrl"]
                .as_str()
                .is_some(),
            "a TS source must come back as an HLS transcode: {source}"
        );
    }

    /// A Dispatcharr channel URL names no `.m3u8` but redirects to a playlist
    /// with relative segment URLs. On a host only we reach, the browser can't
    /// open it, and proxied its segments would resolve against our URL, so it
    /// is remuxed into our own HLS.
    #[tokio::test]
    async fn a_live_hls_source_the_client_cannot_reach_is_remuxed_to_hls() {
        let (server, guard, token) = authenticated_server().await;
        // A loopback host stands in for a tailnet one: both are internal, and
        // the cached probe is only reused while the source answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener
            .local_addr()
            .unwrap();
        tokio::spawn(async move {
            let app = axum::Router::new().fallback(|| async { "#EXTM3U\n" });
            axum::serve(listener, app)
                .await
                .unwrap();
        });
        let url = format!("http://{addr}/proxy/ts/stream/abc?output_format=hls");
        let mut media = crate::integration_test::insert_test_source_with_container(
            &guard.0,
            crate::db::MediaKind::TvChannel,
            VideoContainer::Other("hls".to_string()),
        )
        .await;
        media.stream_info = Some(crate::stream::StreamInfo {
            descriptor: crate::stream::StreamDescriptor::http(url),
            ..Default::default()
        });
        media
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();

        let body = playback_info(&server, &token, media.id, web_client_profile()).await;
        let source = &body["MediaSources"][0];
        assert_eq!(source["SupportsDirectPlay"], false, "{source}");
        let transcoding_url = source["TranscodingUrl"]
            .as_str()
            .unwrap_or_default();
        assert!(
            transcoding_url.contains("/master.m3u8")
                && transcoding_url.contains("VideoCodec=copy"),
            "{source}"
        );
    }

    /// The same profile still direct plays a source it lists.
    #[tokio::test]
    async fn mp4_h264_aac_source_still_direct_plays_in_a_browser() {
        let (server, guard, token) = authenticated_server().await;
        let media = insert_test_source(&guard.0).await;

        let body = playback_info(&server, &token, media.id, web_client_profile()).await;
        let source = &body["MediaSources"][0];
        assert_eq!(source["SupportsDirectPlay"], true, "{source}");
        assert!(source["TranscodingUrl"].is_null(), "{source}");
    }

    /// A native player that lists ts in its direct-play profiles keeps
    /// playing the raw stream directly.
    #[tokio::test]
    async fn live_ts_source_still_direct_plays_when_the_device_lists_ts() {
        let (server, guard, token) = authenticated_server().await;
        let media = crate::integration_test::insert_test_source_with_container(
            &guard.0,
            crate::db::MediaKind::TvChannel,
            VideoContainer::Ts,
        )
        .await;
        let mut profile = web_client_profile();
        profile["Name"] = json!("MPV");
        profile["DirectPlayProfiles"] = json!([{
            "Type": "Video",
            "Container": "mp4,mkv,ts",
            "VideoCodec": "h264,hevc",
            "AudioCodec": "aac,mp3,ac3"
        }]);

        let body = playback_info(&server, &token, media.id, profile).await;
        let source = &body["MediaSources"][0];
        assert_eq!(source["SupportsDirectPlay"], true, "{source}");
    }

    /// The passthrough is only for the playlists ffmpeg refuses by mistake
    /// (`is_rejected_master_playlist`): a live playlist that is simply
    /// unreachable still fails, here rather than later in the player.
    #[tokio::test]
    async fn a_live_hls_playlist_that_cannot_be_reached_still_fails() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        // `.example` never resolves.
        let playlist = "https://live.example/channel/master.m3u8";
        let mut channel = crate::db::Media {
            title: "Unreachable Channel".to_string(),
            kind: crate::db::MediaKind::TvChannel,
            ..Default::default()
        };
        channel
            .save(db)
            .await
            .unwrap();
        let mut stream = crate::db::Media {
            title: "720p".to_string(),
            kind: crate::db::MediaKind::Stream,
            parent_id: Some(channel.id),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http(playlist),
                ..Default::default()
            }),
            ..Default::default()
        };
        stream
            .save(db)
            .await
            .unwrap();

        server
            .post(&format!("/items/{}/playbackinfo", channel.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({ "DeviceProfile": web_client_profile() }))
            .expect_failure()
            .await
            .assert_status(StatusCode::INTERNAL_SERVER_ERROR);

        // Played statically, which only a passthrough source is, a live HLS
        // playlist is a redirect: proxied, its relative variant and segment
        // URLs would resolve against our own URL.
        let resp = server
            .get(&format!(
                "/videos/{}/stream?Static=true&ApiKey={token}",
                channel.id
            ))
            .expect_failure()
            .await;
        resp.assert_status(StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(resp.header("location"), playlist);
    }

    /// `enable_direct_play: false` must force transcoding even with a matching
    /// direct-play profile.
    #[tokio::test]
    async fn test_playbackinfo_force_transcode_when_direct_play_disabled() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "EnableDirectPlay": false,
                "DeviceProfile": {
                    "DirectPlayProfiles": [
                        { "Type": "Video", "Container": "*" }
                    ],
                    "TranscodingProfiles": [],
                    "CodecProfiles": []
                }
            }))
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "MediaSources": [{ "SupportsTranscoding": true }]
        }));
    }

    #[tokio::test]
    async fn test_playbackinfo_accepts_pgs_aliases_for_selected_subtitle() {
        use crate::api::{MediaSourceInfo, MediaStream, MediaStreamType};

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let now = chrono::Utc::now().naive_utc();
        let addon_id = insert_extraction_addon(&guard.0).await;

        let mut media = crate::db::Media {
            title: "PGS Alias Test".to_string(),
            kind: crate::db::MediaKind::Stream,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture.mkv".into(),
                ),
                addon_id: Some(addon_id),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                container: Some(VideoContainer::Mkv),
                default_subtitle_stream_index: Some(2),
                media_streams: vec![
                    MediaStream {
                        codec: Some("h264".to_string()),
                        ref_frames: Some(1),
                        type_: MediaStreamType::Video,
                        index: 0,
                        width: Some(1920),
                        height: Some(1080),
                        ..Default::default()
                    },
                    MediaStream {
                        codec: Some("aac".to_string()),
                        type_: MediaStreamType::Audio,
                        index: 1,
                        ..Default::default()
                    },
                    MediaStream {
                        codec: Some("hdmv_pgs_subtitle".to_string()),
                        type_: MediaStreamType::Subtitle,
                        index: 2,
                        is_text_subtitle_stream: false,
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
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .expect("save media");

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "SubtitleStreamIndex": 2,
                "DeviceProfile": {
                    "DirectPlayProfiles": [
                        { "Type": "Video", "Container": "*", "VideoCodec": "*", "AudioCodec": "*" }
                    ],
                    "SubtitleProfiles": [
                        { "Format": "pgs", "Method": "External" }
                    ],
                    "TranscodingProfiles": [],
                    "CodecProfiles": []
                }
            }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let source = &body["MediaSources"][0];
        let delivery_url = source["MediaStreams"][2]["DeliveryUrl"]
            .as_str()
            .expect("subtitle delivery url");
        let reasons = source["TranscodingReasons"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        assert!(
            delivery_url.contains("/Stream.sup?"),
            "expected PGS alias to map to SUP delivery, got {delivery_url}"
        );
        assert!(
            !reasons
                .iter()
                .any(|r| r.as_str() == Some("SubtitleCodecNotSupported")),
            "PGS alias should not force subtitle transcode: {reasons:?}"
        );
    }

    /// Response always contains a `PlaySessionId`.
    #[tokio::test]
    async fn test_playbackinfo_has_play_session_id() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert!(
            body["PlaySessionId"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "PlaySessionId must be present and non-empty"
        );
    }

    /// When MediaSourceId in the request body equals the item id (Android TV auto-play pattern),
    /// source[0].Id must still equal the item id — not the internal source UUID.
    #[tokio::test]
    async fn test_playbackinfo_media_source_id_equals_item_id() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_test_source(&guard.0).await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            // Android TV sends MediaSourceId == the item id for auto-play
            .json(&json!({ "MediaSourceId": media.id.to_string() }))
            .await;

        resp.assert_status_ok();
        resp.assert_json_contains(&json!({
            "MediaSources": [{
                "Id": media.id.simple().to_string(),
            }]
        }));
    }

    /// When a real specific MediaSourceId is provided (different from the item id),
    /// source[0].Id must equal that source's UUID — not the item id — so the client
    /// can send it back on subsequent requests to resolve the correct stream.
    #[tokio::test]
    async fn test_playbackinfo_specific_media_source_id_preserved() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        // insert_test_source creates a Stream which is already its own source
        let source = insert_test_source(&guard.0).await;

        // Request using just the item id (no MediaSourceId) — source Id will be item id.
        let resp_no_sid = server
            .post(&format!("/items/{}/playbackinfo", source.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;
        resp_no_sid.assert_status_ok();
        let body: serde_json::Value = resp_no_sid.json();
        // Without MediaSourceId the server overrides source[0].Id to the item id.
        assert_eq!(
            body["MediaSources"][0]["Id"]
                .as_str()
                .unwrap(),
            source
                .id
                .simple()
                .to_string(),
            "source Id should equal item id when no MediaSourceId given"
        );

        // Now request with MediaSourceId == item id (Android TV pattern) — same result.
        let resp_with_sid = server
            .post(&format!("/items/{}/playbackinfo", source.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MediaSourceId": source.id.to_string() }))
            .await;
        resp_with_sid.assert_status_ok();
        let body2: serde_json::Value = resp_with_sid.json();
        assert_eq!(
            body2["MediaSources"][0]["Id"]
                .as_str()
                .unwrap(),
            source
                .id
                .simple()
                .to_string(),
            "source Id must equal item id when MediaSourceId == item id (Android TV)"
        );
    }

    /// A Movie with two Stream children and a specific MediaSourceId:
    /// - must return exactly one source
    /// - source Id must equal the requested MediaSourceId (never the other stream's id)
    /// - ETag must also match
    ///
    /// Without MediaSourceId, first source Id must equal the item (Movie) id.
    /// Both paths exercise the unconditional id-stamp that prevents probe fallback
    /// from leaking the fallback stream's UUID to the client.
    #[tokio::test]
    async fn test_playbackinfo_source_id_never_leaks_fallback_id() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let now = chrono::Utc::now().naive_utc();

        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db,
        };

        let make_probe = || MediaSourceInfo {
            container: Some(VideoContainer::Mp4),
            bitrate: Some(8_000_000),
            run_time_ticks: Some(100_000_000),
            media_streams: vec![
                MediaStream {
                    codec: Some("h264".to_string()),
                    ref_frames: Some(1),
                    type_: MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("aac".to_string()),
                    type_: MediaStreamType::Audio,
                    index: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mut movie = db::Media {
            title: "Test Track".to_string(),
            kind: db::MediaKind::Track,
            external_ids: db::ExternalIds {
                youtube_id: Some("test_track_id".to_string()),
                ..Default::default()
            },
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        movie
            .save(&ctx.db)
            .await
            .expect("save track");

        // Mark streams as already-refreshed so refresh_streams exits via the
        // TTL fast-path and never sets streams_refreshed_at to CURRENT_TIMESTAMP
        // (second-granularity). Without this, a second boundary crossed in slow
        // CI would make the staleness filter drop the test streams.
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .expect("set streams_refreshed_at");

        let mut source_a = db::Media {
            title: "1080p".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(movie.id),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture-1080p.mp4".into(),
                ),
                ..Default::default()
            }),
            probe_data: Some(make_probe()),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        source_a
            .save(&ctx.db)
            .await
            .expect("save source_a");

        let mut source_b = db::Media {
            title: "720p".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(movie.id),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture-720p.mp4".into(),
                ),
                ..Default::default()
            }),
            probe_data: Some(make_probe()),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        source_b
            .save(&ctx.db)
            .await
            .expect("save source_b");

        // Specific source requested: must return exactly one source with that id.
        let resp = server
            .post(&format!("/items/{}/playbackinfo", movie.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MediaSourceId": source_a.id.to_string() }))
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "specific source requested: must return exactly one MediaSource"
        );
        assert_eq!(
            body["MediaSources"][0]["Id"]
                .as_str()
                .unwrap(),
            source_a
                .id
                .simple()
                .to_string(),
            "Id must equal the requested MediaSourceId, not source_b's id"
        );
        assert_eq!(
            body["MediaSources"][0]["ETag"]
                .as_str()
                .unwrap(),
            source_a
                .id
                .simple()
                .to_string(),
            "ETag must equal the requested MediaSourceId"
        );

        // No MediaSourceId: first source Id must equal the Movie id.
        let resp2 = server
            .post(&format!("/items/{}/playbackinfo", movie.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;
        resp2.assert_status_ok();
        let body2: serde_json::Value = resp2.json();
        assert_eq!(
            body2["MediaSources"][0]["Id"]
                .as_str()
                .unwrap(),
            movie
                .id
                .simple()
                .to_string(),
            "without MediaSourceId, first source Id must equal the item id, not a stream's id"
        );
        assert_eq!(
            body2["MediaSources"][0]["ETag"]
                .as_str()
                .unwrap(),
            movie
                .id
                .simple()
                .to_string(),
            "without MediaSourceId, ETag must equal the item id"
        );
    }

    #[tokio::test]
    async fn test_kill_active_encodings_no_session_is_noop() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .delete("/videos/activeencodings?DeviceId=test-device&PlaySessionId=nonexistent-session")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn test_kill_active_encodings_with_live_session_returns_204() {
        let (server, _guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let psid = "kill-test-session";

        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": "80ce1832bb797ffafaf65059b8b3dc9e",
                "PlaySessionId": psid,
                "PositionTicks": 0
            }))
            .await;

        let resp = server
            .delete(&format!(
                "/videos/activeencodings?DeviceId=test-device&PlaySessionId={}",
                psid
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);
    }

    /// Full UserConfiguration JSON with sensible defaults. Merge in per-test
    /// overrides before posting to `/users/{id}/configuration`.
    fn default_user_config() -> serde_json::Value {
        json!({
            "PlayDefaultAudioTrack": true,
            "DisplayMissingEpisodes": false,
            "SubtitleMode": "Default",
            "EnableLocalPassword": false,
            "HidePlayedInLatest": true,
            "RememberAudioSelections": true,
            "RememberSubtitleSelections": true,
            "EnableNextEpisodeAutoPlay": true,
            "DisplayCollectionsView": false
        })
    }

    /// Merge `overrides` into `default_user_config()`.
    fn user_config_with(overrides: serde_json::Value) -> serde_json::Value {
        let mut base = default_user_config();
        if let (Some(base_obj), Some(ov_obj)) =
            (base.as_object_mut(), overrides.as_object())
        {
            for (k, v) in ov_obj {
                base_obj.insert(k.clone(), v.clone());
            }
        }
        base
    }

    /// Build a Stream source with Dutch (index 1) and English (index 2) audio tracks.
    async fn insert_multilang_source(ctx: &crate::AppContext) -> crate::db::Media {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db,
        };
        let now = chrono::Utc::now().naive_utc();
        let probe = MediaSourceInfo {
            container: Some(VideoContainer::Mp4),
            bitrate: Some(8_000_000),
            run_time_ticks: Some(100_000_000),
            media_streams: vec![
                MediaStream {
                    codec: Some("h264".to_string()),
                    ref_frames: Some(1),
                    type_: MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("aac".to_string()),
                    type_: MediaStreamType::Audio,
                    index: 1,
                    language: Some("nl".to_string()),
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("aac".to_string()),
                    type_: MediaStreamType::Audio,
                    index: 2,
                    language: Some("en".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut media = db::Media {
            title: "Multilang Test".to_string(),
            kind: db::MediaKind::Stream,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture-multilang.mp4".into(),
                ),
                ..Default::default()
            }),
            probe_data: Some(probe),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        media
            .save(&ctx.db)
            .await
            .expect("insert_multilang_source failed");
        media
    }

    /// `AudioLanguagePreference = "nl"` → Dutch track (index 1) selected as default.
    #[tokio::test]
    async fn test_audio_language_preference_selects_matching_track() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_multilang_source(&guard.0).await;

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

        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(
                json!({ "AudioLanguagePreference": "nl", "PlayDefaultAudioTrack": false }),
            ))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(1),
            "Dutch track (index 1) should be selected when AudioLanguagePreference=nl"
        );
    }

    /// `AudioLanguagePreference` set to a language not present in the source
    /// → nothing matches and no stream is flagged default, so
    /// `DefaultAudioStreamIndex` is the first audio track, as in Jellyfin.
    #[tokio::test]
    async fn test_audio_language_preference_no_match_falls_back_to_first_audio() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_multilang_source(&guard.0).await;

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

        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(
                json!({ "AudioLanguagePreference": "de" }),
            ))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(1),
            "With no German track present and no stream flagged default, the first audio track is the default"
        );
    }

    /// PlayDefaultAudioTrack=true selects the audio track whose language
    /// matches the item's `original_language` from DB metadata, even when it
    /// is not the container's first track (Dutch here, index 1).
    #[tokio::test]
    async fn test_play_default_audio_track_uses_original_language() {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db,
        };
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Build a media item whose original_language is "en" but whose first
        // audio track is Dutch — the server must pick English (index 2).
        let now = chrono::Utc::now().naive_utc();
        let probe = MediaSourceInfo {
            container: Some(VideoContainer::Mp4),
            bitrate: Some(8_000_000),
            run_time_ticks: Some(100_000_000),
            media_streams: vec![
                MediaStream {
                    codec: Some("h264".to_string()),
                    ref_frames: Some(1),
                    type_: MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("aac".to_string()),
                    type_: MediaStreamType::Audio,
                    index: 1,
                    language: Some("nl".to_string()),
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("aac".to_string()),
                    type_: MediaStreamType::Audio,
                    index: 2,
                    language: Some("en".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut media = db::Media {
            title: "Original Lang Test".to_string(),
            kind: db::MediaKind::Stream,
            original_language: Some("en".to_string()),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture-orig-lang.mp4".into(),
                ),
                ..Default::default()
            }),
            probe_data: Some(probe),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        media
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .expect("insert media failed");

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(2),
            "PlayDefaultAudioTrack=true should select the track matching original_language=en (index 2)"
        );
    }

    /// An episode without its own original_language inherits the series' for PlayDefaultAudioTrack.
    #[tokio::test]
    async fn test_play_default_audio_track_inherits_series_original_language() {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db,
        };
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let now = chrono::Utc::now().naive_utc();

        let episode = crate::integration_test::seed_episode(ctx).await;
        sqlx::query("UPDATE media SET original_language = 'en' WHERE id = ?")
            .bind(episode.grandparent_id)
            .execute(&ctx.db)
            .await
            .expect("set series original_language");
        // Mark streams fresh so refresh_streams doesn't replace the fixture source.
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now - chrono::Duration::seconds(30))
            .bind(episode.id)
            .execute(&ctx.db)
            .await
            .expect("set streams_refreshed_at");

        // French is the container default; English is the series' language.
        let probe = MediaSourceInfo {
            container: Some(VideoContainer::Mp4),
            media_streams: vec![
                MediaStream {
                    type_: MediaStreamType::Audio,
                    index: 0,
                    language: Some("fre".to_string()),
                    is_default: true,
                    ..Default::default()
                },
                MediaStream {
                    type_: MediaStreamType::Audio,
                    index: 1,
                    language: Some("eng".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut source = db::Media {
            title: "1080p".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(episode.id),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture-episode-orig-lang.mp4".into(),
                ),
                ..Default::default()
            }),
            probe_data: Some(probe),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        source
            .save(&ctx.db)
            .await
            .expect("save source");

        let resp = server
            .post(&format!("/items/{}/playbackinfo", episode.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(1),
            "PlaybackInfo"
        );

        let resp = server
            .get(&format!("/items/{}", episode.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("Fields", "MediaSources")])
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(1),
            "item details"
        );
    }

    /// After reporting progress with `AudioStreamIndex=2`, the next PlaybackInfo
    /// request should recall that selection as `DefaultAudioStreamIndex`.
    #[tokio::test]
    async fn test_remember_audio_selections_recalls_saved_track() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_multilang_source(&guard.0).await;
        // The index is saved with the release this play session's PlaybackInfo
        // answer selected, as a client plays it.
        let info: serde_json::Value = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await
            .json();
        let psid = info["PlaySessionId"]
            .as_str()
            .expect("PlaySessionId")
            .to_string();

        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id.to_string(),
                "PlaySessionId": psid,
                "PositionTicks": 0
            }))
            .await;

        server
            .post("/sessions/playing/progress")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id.to_string(),
                "PlaySessionId": psid,
                "PositionTicks": 100_000_000i64,
                "AudioStreamIndex": 2
            }))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(2),
            "Saved audio selection (index 2) should be recalled as DefaultAudioStreamIndex"
        );
    }

    /// A remembered track index belongs to the release it was played on. Another
    /// release of the same episode with a different track order gets its
    /// original-language default instead of the language at that index.
    #[tokio::test]
    async fn remembered_audio_index_stays_with_its_release() {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db,
        };
        use uuid::Uuid;
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let ctx = &guard.0;
        let now = chrono::Utc::now().naive_utc();

        let episode = crate::integration_test::seed_episode(ctx).await;
        sqlx::query("UPDATE media SET original_language = 'en' WHERE id = ?")
            .bind(episode.grandparent_id)
            .execute(&ctx.db)
            .await
            .expect("set series original_language");
        // Mark streams fresh so refresh_streams doesn't replace the fixtures.
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now - chrono::Duration::seconds(30))
            .bind(episode.id)
            .execute(&ctx.db)
            .await
            .expect("set streams_refreshed_at");

        let audio = |index: i64, language: &str| MediaStream {
            codec: Some("aac".to_string()),
            type_: MediaStreamType::Audio,
            index,
            language: Some(language.to_string()),
            ..Default::default()
        };
        let mut releases = Vec::new();
        for (title, tracks) in [
            ("compatible", [audio(1, "eng"), audio(2, "rus")]),
            ("quality", [audio(1, "rus"), audio(2, "eng")]),
        ] {
            let mut source = db::Media {
                title: title.to_string(),
                kind: db::MediaKind::Stream,
                parent_id: Some(episode.id),
                stream_info: Some(crate::stream::StreamInfo {
                    descriptor: crate::stream::StreamDescriptor::Local(
                        format!("test-fixture-{title}.mp4").into(),
                    ),
                    ..Default::default()
                }),
                probe_data: Some(MediaSourceInfo {
                    container: Some(VideoContainer::Mp4),
                    media_streams: tracks.to_vec(),
                    ..Default::default()
                }),
                created_at: now,
                updated_at: now,
                ..Default::default()
            };
            source
                .save(&ctx.db)
                .await
                .expect("save source");
            releases.push(source.id);
        }
        let (compatible, quality) = (releases[0], releases[1]);

        let default_audio = |info: &serde_json::Value, release: Uuid| {
            info["MediaSources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| {
                    s["Id"]
                        .as_str()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        == Some(release)
                })
                .unwrap_or_else(|| panic!("release {release} in {info}"))
                ["DefaultAudioStreamIndex"]
                .as_i64()
        };
        let playback_info = |release: Uuid| {
            server
                .post(&format!("/items/{}/playbackinfo", episode.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&json!({ "MediaSourceId": release.to_string() }))
        };

        // Play the compatible release on its English track, index 1.
        let info: serde_json::Value = playback_info(compatible)
            .await
            .json();
        assert_eq!(default_audio(&info, compatible), Some(1));
        let psid = info["PlaySessionId"]
            .as_str()
            .expect("PlaySessionId")
            .to_string();
        for (path, position) in [
            ("/sessions/playing", 0),
            ("/sessions/playing/progress", 100_000_000i64),
        ] {
            server
                .post(path)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&json!({
                    "ItemId": episode.id.to_string(),
                    "MediaSourceId": compatible.to_string(),
                    "PlaySessionId": psid,
                    "PositionTicks": position,
                    "AudioStreamIndex": 1
                }))
                .await
                .assert_status_success();
        }

        let info: serde_json::Value = playback_info(quality)
            .await
            .json();
        assert_eq!(
            default_audio(&info, quality),
            Some(2),
            "index 1 is Russian in this release: English comes from the original language"
        );
        let details: serde_json::Value = server
            .get(&format!("/items/{}", episode.id))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .add_query_params(&[("Fields", "MediaSources")])
            .await
            .json();
        assert_eq!(default_audio(&details, quality), Some(2), "item details");
        let info: serde_json::Value = playback_info(compatible)
            .await
            .json();
        assert_eq!(
            default_audio(&info, compatible),
            Some(1),
            "the release it was saved on still recalls it"
        );
    }

    /// With `RememberAudioSelections=false`, a track switch during playback must
    /// NOT be persisted and must NOT be recalled on the next PlaybackInfo request.
    #[tokio::test]
    async fn test_remember_audio_selections_false_does_not_persist() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_multilang_source(&guard.0).await;
        let psid = "no-recall-audio-test";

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

        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(
                json!({ "RememberAudioSelections": false }),
            ))
            .await;

        server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id.to_string(),
                "PlaySessionId": psid,
                "PositionTicks": 0
            }))
            .await;

        server
            .post("/sessions/playing/progress")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "ItemId": media.id.to_string(),
                "PlaySessionId": psid,
                "PositionTicks": 100_000_000i64,
                "AudioStreamIndex": 2
            }))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(1),
            "With RememberAudioSelections=false, the switch to track 2 is not recalled: the first audio track is the default"
        );
    }

    /// When an item has multiple stream groups, each group's source ID in the
    /// initial PlaybackInfo response must be the StreamGroup UUID (not a stream UUID).
    /// Selecting a group by its UUID must return only streams from that group,
    /// not the first stream from the first group.
    #[tokio::test]
    async fn test_stream_group_selection_uses_group_uuid_and_plays_correct_stream() {
        use crate::{api, db};
        use remux_sdks::remux::{
            FilterMatchMode, SetOp, StreamFilter, StreamQuality, StreamResolution,
            StreamRule,
        };

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let now = chrono::Utc::now().naive_utc();

        // Groups: WEB (priority 0) and Blu-ray (priority 1)
        let _web_group = crate::db::StreamGroup::create(
            &ctx.db,
            "1080p · WEB",
            StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![
                    StreamRule::Resolution {
                        op: SetOp::In,
                        values: vec![StreamResolution::R1080p],
                    },
                    StreamRule::Quality {
                        op: SetOp::In,
                        values: vec![StreamQuality::WebDl, StreamQuality::WebRip],
                    },
                ],
            },
            0,
        )
        .await
        .unwrap();

        let bluray_group = crate::db::StreamGroup::create(
            &ctx.db,
            "1080p · Blu-ray",
            StreamFilter {
                match_mode: FilterMatchMode::All,
                rules: vec![
                    StreamRule::Resolution {
                        op: SetOp::In,
                        values: vec![StreamResolution::R1080p],
                    },
                    StreamRule::Quality {
                        op: SetOp::In,
                        values: vec![StreamQuality::BluRay, StreamQuality::BluRayRemux],
                    },
                ],
            },
            1,
        )
        .await
        .unwrap();

        let make_probe = || api::MediaSourceInfo {
            container: Some(VideoContainer::Mkv),
            bitrate: Some(8_000_000),
            run_time_ticks: Some(100_000_000),
            media_streams: vec![
                api::MediaStream {
                    codec: Some("h264".to_string()),
                    ref_frames: Some(1),
                    type_: api::MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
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
        };

        let mut movie = db::Media {
            title: "Test Movie".to_string(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt9999999").ok(),
                ..Default::default()
            },
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        movie.id = uuid::Uuid::from(&movie.media_id_raw());
        movie
            .save(&ctx.db)
            .await
            .unwrap();

        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .unwrap();

        let mut web_stream = db::Media {
            title: "TestMovie.2026.1080p.WEB-DL.H264.mkv".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(movie.id),
            idx: Some(0),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "TestMovie.2026.1080p.WEB-DL.H264.mkv".into(),
                ),
                filename: Some("TestMovie.2026.1080p.WEB-DL.H264.mkv".to_string()),
                ..Default::default()
            }),
            probe_data: Some(make_probe()),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        web_stream
            .save(&ctx.db)
            .await
            .unwrap();

        let mut bluray_stream = db::Media {
            title: "TestMovie.2026.1080p.BluRay.x264.mkv".to_string(),
            kind: db::MediaKind::Stream,
            parent_id: Some(movie.id),
            idx: Some(1),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "TestMovie.2026.1080p.BluRay.x264.mkv".into(),
                ),
                filename: Some("TestMovie.2026.1080p.BluRay.x264.mkv".to_string()),
                ..Default::default()
            }),
            probe_data: Some(make_probe()),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        bluray_stream
            .save(&ctx.db)
            .await
            .unwrap();

        let resp = server
            .post(&format!("/items/{}/playbackinfo", movie.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        let sources = body["MediaSources"]
            .as_array()
            .unwrap();

        assert_eq!(sources.len(), 2, "expected one source per group");
        // Source[0] (WEB group) gets its Id overridden to item_id
        assert_eq!(
            sources[0]["Id"]
                .as_str()
                .unwrap(),
            movie
                .id
                .simple()
                .to_string()
        );
        // Source[1] (Blu-ray group) must carry the StreamGroup UUID, not a stream UUID
        assert_eq!(
            sources[1]["Id"]
                .as_str()
                .unwrap(),
            bluray_group
                .id
                .simple()
                .to_string(),
            "blu-ray group source Id must be the StreamGroup UUID"
        );

        let resp2 = server
            .post(&format!("/items/{}/playbackinfo", movie.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MediaSourceId": bluray_group.id.to_string() }))
            .await;
        resp2.assert_status_ok();
        let body2: serde_json::Value = resp2.json();
        let sources2 = body2["MediaSources"]
            .as_array()
            .unwrap();

        assert_eq!(
            sources2.len(),
            1,
            "specific group request must return one source"
        );
        // The source Id must remain the group UUID (not the item Id)
        assert_eq!(
            sources2[0]["Id"]
                .as_str()
                .unwrap(),
            bluray_group
                .id
                .simple()
                .to_string(),
            "source Id must be the Blu-ray group UUID"
        );
        // Path must reference the blu-ray stream file, not the WEB stream
        let path = sources2[0]["Path"]
            .as_str()
            .unwrap_or("");
        assert!(
            path.contains(
                &bluray_stream
                    .id
                    .to_string()
            ),
            "source Path must reference the Blu-ray stream ({}), got: {path}",
            bluray_stream.id
        );
    }

    /// When the client POSTs an explicit `AudioStreamIndex`, language preference
    /// must not override `DefaultAudioStreamIndex` in the response.
    #[tokio::test]
    async fn test_client_audio_index_skips_language_preference() {
        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let media = insert_multilang_source(&guard.0).await;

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

        // Language preference would normally select Dutch (index 1)
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(
                json!({ "AudioLanguagePreference": "nl" }),
            ))
            .await;

        // Client explicitly requests English (index 2)
        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "AudioStreamIndex": 2 }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_ne!(
            body["MediaSources"][0]["DefaultAudioStreamIndex"].as_i64(),
            Some(1),
            "Client's explicit AudioStreamIndex must prevent language preference from selecting Dutch (index 1)"
        );
    }

    /// Insert an addon row that has opted in to subtitle extraction.
    async fn insert_extraction_addon(ctx: &crate::AppContext) -> uuid::Uuid {
        use crate::addons::addon::Addon;
        use chrono::Utc;
        use remux_sdks::{remux::AddonPresetRef, stremio::ResourceType};
        use uuid::Uuid;
        let now = Utc::now().naive_utc();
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
            created_at: now,
            updated_at: now,
        };
        addon
            .insert(&ctx.db)
            .await
            .unwrap();
        addon.id
    }

    /// Build a Stream with French (index 2) and English (index 3) subtitle tracks.
    async fn insert_subtitle_source(ctx: &crate::AppContext) -> crate::db::Media {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db,
        };
        let addon_id = insert_extraction_addon(ctx).await;
        let now = chrono::Utc::now().naive_utc();
        let probe = MediaSourceInfo {
            container: Some(VideoContainer::Mkv),
            bitrate: Some(8_000_000),
            run_time_ticks: Some(100_000_000),
            media_streams: vec![
                MediaStream {
                    codec: Some("h264".to_string()),
                    ref_frames: Some(1),
                    type_: MediaStreamType::Video,
                    index: 0,
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("aac".to_string()),
                    type_: MediaStreamType::Audio,
                    index: 1,
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("subrip".to_string()),
                    type_: MediaStreamType::Subtitle,
                    index: 2,
                    language: Some("fra".to_string()),
                    is_text_subtitle_stream: true,
                    ..Default::default()
                },
                MediaStream {
                    codec: Some("subrip".to_string()),
                    type_: MediaStreamType::Subtitle,
                    index: 3,
                    language: Some("eng".to_string()),
                    is_text_subtitle_stream: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut media = db::Media {
            title: "Subtitle Fallback Test".to_string(),
            kind: db::MediaKind::Stream,
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "test-fixture-subs.mkv".into(),
                ),
                addon_id: Some(addon_id),
                ..Default::default()
            }),
            probe_data: Some(probe),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        media
            .save(&ctx.db)
            .await
            .expect("insert_subtitle_source failed");
        media
    }

    /// When the user has no SubtitleLanguagePreference, the server's
    /// preferred_metadata_language fires as a fallback.
    #[tokio::test]
    async fn test_server_metadata_language_fallback_selects_subtitle() {
        use crate::{api::ServerConfiguration, db::Settings};

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let media = insert_subtitle_source(ctx).await;

        Settings::set_config(
            &ctx.db,
            &ServerConfiguration {
                preferred_metadata_language: Some("fr".to_string()),
                ..ServerConfiguration::default()
            },
        )
        .await
        .expect("set server config");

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
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(json!({ "SubtitleMode": "Always" })))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultSubtitleStreamIndex"].as_i64(),
            Some(2),
            "server preferred_metadata_language 'fr' should select the French subtitle (index 2) when user has no preference"
        );
    }

    /// When the user has a SubtitleLanguagePreference that matches nothing, the server
    /// fallback must NOT fire — user preference wins even if it selects nothing.
    #[tokio::test]
    async fn test_server_fallback_does_not_fire_when_user_pref_set() {
        use crate::{api::ServerConfiguration, db::Settings};

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let media = insert_subtitle_source(ctx).await;

        Settings::set_config(
            &ctx.db,
            &ServerConfiguration {
                preferred_metadata_language: Some("fr".to_string()),
                ..ServerConfiguration::default()
            },
        )
        .await
        .expect("set server config");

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
        // User prefers Japanese — not available in the fixture
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(
                json!({ "SubtitleLanguagePreference": "jpn" }),
            ))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert!(
            body["MediaSources"][0]["DefaultSubtitleStreamIndex"].is_null(),
            "server fallback must not fire when user has a preference set, even if it matches nothing; no stream is flagged default"
        );
    }

    /// Jellyfin web/SDK send `"SubtitleLanguagePreference": ""` (empty string, not
    /// null) when the user has not configured a subtitle language. The server
    /// metadata-language fallback must still fire in that case.
    #[tokio::test]
    async fn test_server_fallback_fires_when_user_pref_is_empty_string() {
        use crate::{api::ServerConfiguration, db::Settings};

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let media = insert_subtitle_source(ctx).await;

        Settings::set_config(
            &ctx.db,
            &ServerConfiguration {
                preferred_metadata_language: Some("fr".to_string()),
                ..ServerConfiguration::default()
            },
        )
        .await
        .expect("set server config");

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
        // Jellyfin sends an empty string when no subtitle language is configured
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(
                json!({ "SubtitleLanguagePreference": "", "SubtitleMode": "Always" }),
            ))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultSubtitleStreamIndex"].as_i64(),
            Some(2),
            "empty-string SubtitleLanguagePreference should be treated as unset, so the server fallback (fr) selects French subtitle (index 2)"
        );
    }
    /// probe.rs sets `default_subtitle_stream_index` to the first subtitle stream
    /// unconditionally (ignoring the container's disposition flags). Because
    /// `apply_user_playback_prefs` only runs its preference/fallback blocks when
    /// `default_subtitle_stream_index.is_none()`, the server metadata-language
    /// fallback never fires for real probed media. This test reproduces that.
    #[tokio::test]
    async fn test_server_fallback_ignored_when_probe_pre_set_default() {
        use crate::{api::ServerConfiguration, db::Settings};

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;

        // Mimic probe_media(): default subtitle index pre-set to the first subtitle
        // (eng, index 3) regardless of what the server fallback would pick.
        let mut media = insert_subtitle_source(ctx).await;
        if let Some(pd) = media
            .probe_data
            .as_mut()
        {
            pd.default_subtitle_stream_index = Some(3);
        }
        media
            .save(&ctx.db)
            .await
            .expect("re-save media");

        Settings::set_config(
            &ctx.db,
            &ServerConfiguration {
                preferred_metadata_language: Some("fr".to_string()),
                ..ServerConfiguration::default()
            },
        )
        .await
        .expect("set server config");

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
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&user_config_with(json!({ "SubtitleMode": "Always" })))
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultSubtitleStreamIndex"].as_i64(),
            Some(2),
            "server metadata-language fallback (fr) should override the probe's container default (eng, index 3)"
        );
    }

    /// When the user has no subtitle preference AND the server has no metadata
    /// language, the container's default subtitle stream (the is_default flag
    /// recorded by the probe) is used as the last fallback — and the stream's
    /// is_default flag is left untouched.
    #[tokio::test]
    async fn test_container_default_subtitle_used_as_last_fallback() {
        use crate::{api::ServerConfiguration, db::Settings};

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;

        // Probe-style: the container flags eng (index 3) as the default subtitle.
        let mut media = insert_subtitle_source(ctx).await;
        if let Some(pd) = media
            .probe_data
            .as_mut()
        {
            for s in &mut pd.media_streams {
                if matches!(s.type_, crate::api::MediaStreamType::Subtitle) {
                    s.is_default = s.index == 3;
                }
            }
            pd.default_subtitle_stream_index = Some(3);
        }
        media
            .save(&ctx.db)
            .await
            .expect("re-save media");

        // No global metadata language configured at all.
        Settings::set_config(
            &ctx.db,
            &ServerConfiguration {
                preferred_metadata_language: None,
                ..ServerConfiguration::default()
            },
        )
        .await
        .expect("set server config");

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
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&default_user_config())
            .await;

        let resp = server
            .post(&format!("/items/{}/playbackinfo", media.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({}))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["DefaultSubtitleStreamIndex"].as_i64(),
            Some(3),
            "container default subtitle (eng, index 3) should be used when no user preference and no global metadata language exist"
        );
        // The stream's is_default flag must be left exactly as the container set it.
        let subs = &body["MediaSources"][0]["MediaStreams"];
        for s in subs
            .as_array()
            .unwrap()
        {
            if s["Type"] == "Subtitle" {
                assert_eq!(
                    s["IsDefault"]
                        .as_bool()
                        .unwrap(),
                    s["Index"]
                        .as_i64()
                        .unwrap()
                        == 3,
                    "subtitle is_default flags must be preserved untouched"
                );
            }
        }
    }

    /// A title the user's policy hides can't be streamed, not even through an
    /// allowed title's PlaybackInfo that names the hidden stream as its source.
    #[tokio::test]
    async fn policy_hidden_title_cannot_be_streamed() {
        use crate::{
            api::{MediaSourceInfo, MediaStream, MediaStreamType},
            db, stream,
        };

        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let set_age_limit = |age: i32| async move {
            let mut user = db::User::get_by_username(db, "test")
                .await
                .unwrap()
                .unwrap();
            let mut policy = user
                .policy
                .map(|p| p.0)
                .unwrap_or_default();
            policy.max_parental_rating = Some(age);
            user.policy = Some(sqlx::types::Json(policy));
            user.save(db)
                .await
                .unwrap();
        };

        let movie = |title: &str, age: i32, tmdb: i64| db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Movie,
            certification_age: Some(age),
            external_ids: db::ExternalIds {
                tmdb: Some(tmdb),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut allowed = movie("Family Movie", 0, 9000001);
        let mut hidden = movie("Restricted Movie", 16, 9000002);
        allowed
            .save(db)
            .await
            .unwrap();
        hidden
            .save(db)
            .await
            .unwrap();
        let fixture = std::env::temp_dir()
            .join(format!("remux-policy-{}.mkv", uuid::Uuid::new_v4()));
        tokio::fs::write(&fixture, b"0123456789abcdef")
            .await
            .unwrap();
        let mut hidden_stream = db::Media {
            kind: db::MediaKind::Stream,
            parent_id: Some(hidden.id),
            stream_info: Some(stream::StreamInfo {
                descriptor: stream::StreamDescriptor::Local(fixture.clone()),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                container: Some(VideoContainer::Mkv),
                media_streams: vec![
                    MediaStream {
                        codec: Some("h264".to_string()),
                        type_: MediaStreamType::Video,
                        index: 0,
                        ..Default::default()
                    },
                    MediaStream {
                        codec: Some("aac".to_string()),
                        type_: MediaStreamType::Audio,
                        index: 1,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        hidden_stream
            .save(db)
            .await
            .unwrap();
        let stream_path = format!("/videos/{}/stream.mkv", hidden_stream.id);
        let playback_info = |item: uuid::Uuid| {
            server
                .post(&format!("/items/{item}/playbackinfo"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&json!({ "MediaSourceId": hidden_stream.id }))
        };

        set_age_limit(0).await;
        playback_info(hidden.id)
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);
        let body: serde_json::Value = playback_info(allowed.id)
            .await
            .json();
        assert_eq!(
            body["MediaSources"][0]["Id"],
            json!(
                allowed
                    .id
                    .simple()
                    .to_string()
            ),
            "{body}"
        );
        server
            .get(&stream_path)
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .expect_failure()
            .await
            .assert_status(StatusCode::NOT_FOUND);

        // Once the limit allows the title, the same requests succeed.
        set_age_limit(16).await;
        playback_info(hidden.id)
            .await
            .assert_status_ok();
        server
            .get(&stream_path)
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .add_header(http::header::RANGE, HeaderValue::from_static("bytes=4-7"))
            .await
            .assert_status(StatusCode::PARTIAL_CONTENT);

        let _ = tokio::fs::remove_file(fixture).await;
    }

    #[tokio::test]
    async fn uncached_stream_probe_failure_returns_ok_with_placeholder_instead_of_500()
    {
        let upstream = httpmock::MockServer::start();
        upstream.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/uncached.mkv");
            then.status(503)
                .body("not cached yet");
        });

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let ctx = &guard.0;
        let now = chrono::Utc::now().naive_utc();

        let movie = crate::integration_test::seed_movie(ctx).await;
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(movie.id)
            .execute(&ctx.db)
            .await
            .unwrap();

        let mut source = crate::db::Media {
            title: "TestMovie.2026.1080p.WEB.mkv".to_string(),
            kind: crate::db::MediaKind::Stream,
            parent_id: Some(movie.id),
            idx: Some(0),
            stream_info: Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http(
                    upstream.url("/uncached.mkv"),
                ),
                filename: Some("TestMovie.2026.1080p.WEB.mkv".to_string()),
                service_id: Some("realdebrid".to_string()),
                service_cached: Some(false),
                ..Default::default()
            }),
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        source
            .save(&ctx.db)
            .await
            .unwrap();

        let resp = server
            .post(&format!("/items/{}/playbackinfo", movie.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({ "MediaSourceId": source.id.simple().to_string() }))
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["MediaSources"][0]["Name"].as_str(),
            Some("No streams found")
        );
    }
}
