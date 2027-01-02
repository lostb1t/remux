use crate::ids::UserId;
use std::collections::HashMap;

use anyhow::Context;
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::header,
    response::IntoResponse,
};
use axum_extra::extract::Query;
use http::StatusCode;
use remux_macros::{delete, get, post, query};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    AppState, IntoApiError, OptionExt, ResultExt, api,
    api::system::QuickConnectEntry,
    common::{get_uuid, server_id},
    db,
    db::{auth, user::User},
    services::MediaResolveService,
    signals::{
        Event, MarkFavoriteInfo, MarkPlayedInfo, MarkUnplayedInfo, RatingInfo,
        UnmarkFavoriteInfo, UserDataSavedInfo, UserDeletedInfo, UserFlagChangedInfo,
        UserUpdatedInfo,
    },
};
use axum_anyhow::ApiResult as Result;
use remux_sdks::remux::Username;

use super::{
    items::{ItemsQueryResultBuilder, get_items, items, items_flat, items_get},
    mock_items,
    shows::{livetv_view_item, next_up_candidates},
};

async fn active_metadata_languages(
    state: &AppState,
) -> std::collections::BTreeSet<remux_sdks::remux::MetadataLanguage> {
    let server = db::Settings::get_config_or_default(
        &state
            .ctx
            .db,
    )
    .await;
    db::active_metadata_languages(
        &state
            .ctx
            .db,
        server
            .preferred_metadata_language
            .as_deref(),
    )
    .await
    .unwrap_or_default()
}

/// After a configuration save: when it makes a metadata language active,
/// run a full metadata refresh to fetch it.
async fn after_metadata_language_change(
    state: &AppState,
    before: &std::collections::BTreeSet<remux_sdks::remux::MetadataLanguage>,
) {
    state
        .ctx
        .store
        .delete(crate::addons::tmdb::TRANSLATION_LANGUAGES_CACHE_KEY);
    let after = active_metadata_languages(state).await;
    let added: Vec<_> = after
        .difference(before)
        .collect();
    if !added.is_empty() {
        tracing::info!(languages = ?added, "new metadata language selected, refreshing metadata");
        let _ = state
            .tasks
            .run_task("RefreshAllMeta")
            .await;
    }
}

#[post("/users/{user_id}/configuration")]
pub async fn user_configuration_update(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(user_id): Path<Uuid>,
    payload: std::result::Result<Json<api::UserConfiguration>, JsonRejection>,
) -> Result<impl IntoResponse> {
    let Json(mut payload) =
        payload.context_bad_request("Invalid user configuration")?;
    require_self_or_admin(user_id, &session)?;
    let target_id = user_id;
    normalize_ordered_views(
        &state
            .ctx
            .db,
        target_id,
        &mut payload,
    )
    .await?;
    let languages_before = active_metadata_languages(&state).await;
    db::User::save_configuration(
        &state
            .ctx
            .db,
        &target_id,
        &payload,
    )
    .await?;
    after_metadata_language_change(&state, &languages_before).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Jellyfin SDK-compatible route: POST /Users/Configuration
///
/// The URL-rewrite middleware lowercases all non-file paths, so the registered
/// route is `/users/configuration`. This route always updates the authenticated
/// session user's own configuration. Use POST /users/{user_id}/configuration to
/// update another user's configuration as an admin.
#[post("/users/configuration")]
pub async fn user_configuration_legacy(
    State(state): State<AppState>,
    session: auth::AuthSession,
    payload: std::result::Result<Json<api::UserConfiguration>, JsonRejection>,
) -> Result<impl IntoResponse> {
    let Json(mut payload) =
        payload.context_bad_request("Invalid user configuration")?;
    let target_id = session
        .user
        .id;
    normalize_ordered_views(
        &state
            .ctx
            .db,
        target_id,
        &mut payload,
    )
    .await?;
    let languages_before = active_metadata_languages(&state).await;
    db::User::save_configuration(
        &state
            .ctx
            .db,
        &target_id,
        &payload,
    )
    .await?;
    after_metadata_language_change(&state, &languages_before).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(::schemars::JsonSchema, Deserialize)]
pub struct DisplayPrefQuery {
    client: String,
}

#[get("/displaypreferences/{id}")]
pub async fn get_display_preferences(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<String>,
    Query(q): Query<DisplayPrefQuery>,
) -> Result<impl IntoResponse> {
    let result = db::JellyfinDisplayPrefs::get_by_filter(
        &state
            .ctx
            .db,
        &db::JellyfinDisplayPrefsFilter {
            id: Some(vec![id]),
            client: Some(
                q.client
                    .clone(),
            ),
            user_id: Some(user.id),
            ..Default::default()
        },
    )
    .await?;

    let mut prefs = if let Some(record) = result
        .records
        .first()
    {
        record.clone()
    } else {
        db::JellyfinDisplayPrefs {
            client: Some(q.client),
            ..Default::default()
        }
    };

    if !prefs
        .data
        .custom_prefs
        .keys()
        .any(|k| k.starts_with("homesection"))
    {
        prefs
            .data
            .custom_prefs
            .extend(db::default_homescreen_custom_prefs());
    }

    Ok(Json(api::db_display_prefs_to_dto(prefs)))
}

#[post("/displaypreferences/{id}")]
pub async fn update_display_preferences(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<String>,
    Query(q): Query<DisplayPrefQuery>,
    Json(payload): Json<api::DisplayPreferencesDto>,
) -> Result<impl IntoResponse> {
    let prefs = db::JellyfinDisplayPrefs {
        id: id.clone(),
        user_id: user.id,
        client: Some(
            q.client
                .clone(),
        ),
        data: sqlx::types::Json(db::JellyfinDisplayPrefsData::from(payload)),
    };

    prefs
        .save(
            &state
                .ctx
                .db,
        )
        .await?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A disabled account can't sign in (`Policy.IsDisabled`), as in Jellyfin.
fn require_enabled(user: &User) -> Result<()> {
    if user.is_disabled() {
        return Err(anyhow::anyhow!("user account is disabled")
            .context_forbidden("User account has been disabled."));
    }
    Ok(())
}

fn require_self_or_admin(target_id: Uuid, session: &auth::AuthSession) -> Result<()> {
    if target_id
        != session
            .user
            .id
        && !session
            .user
            .is_admin
    {
        return Err(anyhow::anyhow!("Forbidden").context_unauthorized("forbidden"));
    }
    Ok(())
}

async fn build_auth_response(
    state: &AppState,
    device: auth::Device,
    user: db::User,
) -> Result<Json<api::AuthenticationResult>> {
    let session_info = api::SessionInfoDto {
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
        user_name: Some(
            user.username
                .clone(),
        ),
        server_id: server_id(),
        is_active: true,
        play_state: Some(api::PlayerStateInfo::default()),
        capabilities: Some(api::ClientCapabilitiesDto {
            supports_persistent_identifier: true,
            ..Default::default()
        }),
        ..Default::default()
    };

    let now = chrono::Utc::now();
    let mut user_dto = user_dto(
        &state
            .ctx
            .db,
        &state
            .ctx
            .config
            .data_dir,
        user,
    )
    .await?;
    user_dto.last_login_date = Some(now);
    user_dto.last_activity_date = Some(now);

    Ok(Json(api::AuthenticationResult {
        access_token: Some(
            device
                .access_token
                .into_inner(),
        ),
        server_id: server_id(),
        session_info: Some(session_info),
        user: Some(user_dto),
    }))
}

#[post("/users/authenticatebyname")]
pub async fn users_authenticatebyname(
    State(state): State<AppState>,
    auth_header: auth::JellyfinAuthHeader,
    Json(data): Json<api::AuthenticateUserByName>,
) -> Result<impl IntoResponse> {
    let username = data
        .username
        .as_deref()
        .unwrap_or("");
    // As in Jellyfin, this sign-in logs out the device's sessions that
    // existed when it started, and sign-ins that overlap it keep theirs.
    let earlier_tokens = auth::Device::tokens_at_sign_in(
        &state
            .ctx
            .db,
        username,
        auth_header
            .device_id
            .as_deref(),
    )
    .await?;
    let user = User::authenticate(
        &state
            .ctx
            .db,
        username,
        data.pw
            .as_deref()
            .unwrap_or(""),
    )
    .await?
    .context_unauthorized("not found")?;
    require_enabled(&user)?;
    let device = auth::Device::new_from_header(auth_header, &user)?;
    device
        .save_sign_in(
            &state
                .ctx
                .db,
            &earlier_tokens,
        )
        .await?;

    build_auth_response(&state, device, user).await
}

#[post("/users/authenticatewithquickconnect")]
pub async fn authenticate_with_quickconnect(
    State(state): State<AppState>,
    auth_header: auth::JellyfinAuthHeader,
    Json(body): Json<api::AuthenticateWithQuickConnect>,
) -> Result<impl IntoResponse> {
    let entry = state
        .ctx
        .store
        .get::<QuickConnectEntry>(crate::store_keys::quick_connect(&body.secret))
        .context_unauthorized("QuickConnect request not found or expired")?;

    if !entry.authenticated {
        return Err(anyhow::anyhow!("not authenticated"))
            .context_unauthorized("QuickConnect request has not been approved yet");
    }

    let user_id = entry
        .user_id
        .context_unauthorized("QuickConnect entry missing user")?;

    let user = db::User::get_by_id(
        &state
            .ctx
            .db,
        &user_id,
    )
    .await?
    .context_unauthorized("User not found")?;
    require_enabled(&user)?;

    let device = auth::Device {
        id: auth_header
            .device_id
            .unwrap_or_else(|| get_uuid().to_string()),
        name: auth_header
            .device
            .unwrap_or_else(|| "QuickConnect".to_string()),
        app_name: auth_header
            .client
            .unwrap_or_else(|| "QuickConnect".to_string()),
        app_version: auth_header
            .version
            .unwrap_or_else(|| "1.0".to_string()),
        user_id: user.id,
        access_token: get_uuid()
            .to_string()
            .into(),
        last_activity_at: None,
        capabilities: None,
        device_profile: None,
        is_4k_capable: None,
        remote_ip: None,
        created_at: None,
    };
    device
        .save(
            &state
                .ctx
                .db,
        )
        .await?;

    // clean up store entries
    state
        .ctx
        .store
        .delete(crate::store_keys::quick_connect(&body.secret));
    state
        .ctx
        .store
        .delete(crate::store_keys::quick_connect_code(&entry.code));

    build_auth_response(&state, device, user).await
}

#[get("/users", response = Vec<crate::api::UserDto>)]
pub async fn users(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    let users = db::User::get_by_filter(
        &state
            .ctx
            .db,
        &db::UserFilter {
            ..Default::default()
        },
    )
    .await?
    .records;

    Ok(Json(
        user_dtos(
            &state
                .ctx
                .db,
            &state
                .ctx
                .config
                .data_dir,
            users,
        )
        .await?,
    ))
}

#[get("/users/me", response = crate::api::UserDto)]
pub async fn users_me(
    State(state): State<AppState>,
    session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(Json(
        user_dto(
            &state
                .ctx
                .db,
            &state
                .ctx
                .config
                .data_dir,
            session.user,
        )
        .await?,
    )
    .into_response())
}

#[post("/users/{user_id}/favoriteitems/{id}")]
pub async fn mark_favorite(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context("not found")?;
    let ms = media
        .mark_favorite(
            &state
                .ctx
                .db,
            &user,
        )
        .await?;
    state
        .ctx
        .signals
        .emit(Event::MarkFavorite(MarkFavoriteInfo {
            user_id: user.id,
            media_id: media.id,
        }));
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

#[delete("/users/{user_id}/favoriteitems/{id}")]
pub async fn unmark_favorite(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context("not found")?;
    let ms = media
        .unmark_favorite(
            &state
                .ctx
                .db,
            &user,
        )
        .await?;
    state
        .ctx
        .signals
        .emit(Event::UnmarkFavorite(UnmarkFavoriteInfo {
            user_id: user.id,
            media_id: media.id,
        }));
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

async fn unmark_favorite_inner(
    state: AppState,
    user: db::User,
    id: Uuid,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context("not found")?;
    let ms = media
        .unmark_favorite(
            &state
                .ctx
                .db,
            &user,
        )
        .await?;
    state
        .ctx
        .signals
        .emit(Event::UnmarkFavorite(UnmarkFavoriteInfo {
            user_id: user.id,
            media_id: media.id,
        }));
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

#[get("/users/{user_id}/favoriteitems/{id}/delete")]
pub async fn unmark_favorite_get(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    unmark_favorite_inner(state, user, id).await
}

#[post("/users/{user_id}/favoriteitems/{id}/delete")]
pub async fn unmark_favorite_post(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    unmark_favorite_inner(state, user, id).await
}

#[post("/userfavoriteitems/{id}")]
pub async fn mark_favorite_modern(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("Item not found")?;
    let s = media
        .mark_favorite(
            &state
                .ctx
                .db,
            &user,
        )
        .await?;
    state
        .ctx
        .signals
        .emit(Event::MarkFavorite(MarkFavoriteInfo {
            user_id: user.id,
            media_id: media.id,
        }));
    Ok(Json(api::db_state_to_dto(s, &media)).into_response())
}

#[delete("/userfavoriteitems/{id}")]
pub async fn unmark_favorite_modern(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("Item not found")?;
    let s = media
        .unmark_favorite(
            &state
                .ctx
                .db,
            &user,
        )
        .await?;
    state
        .ctx
        .signals
        .emit(Event::UnmarkFavorite(UnmarkFavoriteInfo {
            user_id: user.id,
            media_id: media.id,
        }));
    Ok(Json(api::db_state_to_dto(s, &media)).into_response())
}

/// Sets or clears a remux-only mark (watchlist, ignored) for `user` and
/// emits the signal that keeps WebSocket clients in step. Shared by the
/// watchlist and ignore routes so neither can change the state silently.
pub(crate) async fn set_user_flag(
    state: AppState,
    user: db::User,
    id: Uuid,
    flag: db::UserFlag,
    on: bool,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("Item not found")?;
    let ms = media
        .set_user_flag(
            &state
                .ctx
                .db,
            &user,
            flag,
            on,
        )
        .await?;
    state
        .ctx
        .signals
        .emit(Event::UserFlagChanged(UserFlagChangedInfo {
            user_id: user.id,
            media_id: media.id,
            flag,
            on,
        }));
    Ok(Json(api::RemuxUserFlags {
        watchlist: ms.watchlist,
        ignored: ms.ignored,
    })
    .into_response())
}

#[post("/remux/users/{user_id}/watchlist/{id}")]
pub async fn add_to_watchlist(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_user_flag(state, user, id, db::UserFlag::Watchlist, true).await
}

#[delete("/remux/users/{user_id}/watchlist/{id}")]
pub async fn remove_from_watchlist(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_user_flag(state, user, id, db::UserFlag::Watchlist, false).await
}

#[post("/remux/users/{user_id}/ignored/{id}")]
pub async fn ignore_item(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_user_flag(state, user, id, db::UserFlag::Ignored, true).await
}

#[delete("/remux/users/{user_id}/ignored/{id}")]
pub async fn unignore_item(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_user_flag(state, user, id, db::UserFlag::Ignored, false).await
}

/// Marks an item played or unplayed for `user` and emits the matching signal
/// (webhooks, websocket, media tracker). Shared by every mark-played route
/// (`/users/{user_id}/playeditems/{id}` and `/userplayeditems/{id}`) so none
/// of them can update the state without telling the subscribers.
pub(crate) async fn set_played(
    state: &AppState,
    user: &db::User,
    id: Uuid,
    played: bool,
) -> Result<axum::response::Response> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    if played {
        // Played state on a series covers its episodes, which a catalog
        // import may have left unfetched.
        MediaResolveService::walk_deferred_children(
            media.id,
            crate::services::ChildrenWanted::All,
            &state.ctx,
        )
        .await;
    }
    let (ms, event) = if played {
        let server_config = db::Settings::get_config_or_default(
            &state
                .ctx
                .db,
        )
        .await;
        let ms = media
            .mark_played(
                &state
                    .ctx
                    .db,
                user,
                true,
                server_config.release_date_threshold(),
            )
            .await?;
        let info = MarkPlayedInfo {
            user_id: user.id,
            media_id: media.id,
        };
        (ms, Event::MarkPlayed(info))
    } else {
        let ms = media
            .mark_unplayed(
                &state
                    .ctx
                    .db,
                user,
                true,
            )
            .await?;
        let info = MarkUnplayedInfo {
            user_id: user.id,
            media_id: media.id,
        };
        (ms, Event::MarkUnplayed(info))
    };
    state
        .ctx
        .signals
        .emit(event);
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

#[post("/users/{user_id}/playeditems/{id}")]
pub async fn mark_played(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_played(&state, &user, id, true).await
}

#[delete("/users/{user_id}/playeditems/{id}")]
pub async fn unmark_played(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_played(&state, &user, id, false).await
}

#[get("/users/{user_id}/playeditems/{id}/delete")]
pub async fn unmark_played_get(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_played(&state, &user, id, false).await
}

#[post("/users/{user_id}/playeditems/{id}/delete")]
pub async fn unmark_played_post(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    set_played(&state, &user, id, false).await
}

#[query]
pub struct RatingQuery {
    /// Jellyfin's shorthand: true stores 10, false stores 1, absent clears it.
    pub likes: Option<bool>,
    /// Explicit 0-10 score. Wins over `likes` when both are given.
    pub rating: Option<f64>,
}

impl RatingQuery {
    /// The score to store, or `None` to clear.
    fn parse(&self) -> Result<Option<db::UserRating>> {
        match self.rating {
            Some(r) => Ok(Some(
                db::UserRating::try_from(r)
                    .context_bad_request("rating must be between 0 and 10")?,
            )),
            None => Ok(self
                .likes
                .map(db::UserRating::from_likes)),
        }
    }
}

/// Jellyfin's /Rating endpoint is a shorthand over the 0-10 `Rating`, writing
/// 10 or 1 rather than a separate field.
#[post("/useritems/{id}/rating")]
pub async fn update_item_rating(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
    Query(q): Query<RatingQuery>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    let rating = q.parse()?;
    let ms = db::UserMediaState::set_rating(
        &state
            .ctx
            .db,
        &user,
        &media,
        rating,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(Event::Rating(RatingInfo {
            user_id: user.id,
            media_id: media.id,
            rating: rating.map(|r| r.value() as f32),
        }));
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

#[delete("/useritems/{id}/rating")]
pub async fn delete_item_rating(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    let ms = db::UserMediaState::set_rating(
        &state
            .ctx
            .db,
        &user,
        &media,
        None,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(Event::Rating(RatingInfo {
            user_id: user.id,
            media_id: media.id,
            rating: None,
        }));
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

#[post("/users/{user_id}/items/{id}/rating")]
pub async fn update_item_rating_legacy(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
    Query(q): Query<RatingQuery>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    let rating = q.parse()?;
    let ms = db::UserMediaState::set_rating(
        &state
            .ctx
            .db,
        &user,
        &media,
        rating,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(Event::Rating(RatingInfo {
            user_id: user.id,
            media_id: media.id,
            rating: rating.map(|r| r.value() as f32),
        }));
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

#[delete("/users/{user_id}/items/{id}/rating")]
pub async fn delete_item_rating_legacy(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    let ms = db::UserMediaState::set_rating(
        &state
            .ctx
            .db,
        &user,
        &media,
        None,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(Event::Rating(RatingInfo {
            user_id: user.id,
            media_id: media.id,
            rating: None,
        }));
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

/// Jellyfin's generic user-data sync endpoint, distinct from the narrower
/// `/rating` and `/userplayeditems` endpoints above: a client (e.g. the
/// CrossWatch sync tool) restoring state from another server sends whichever
/// fields it has in one call rather than making several separate requests.
/// Each present field is applied independently — see
/// `UserMediaState::apply_update` for why this must not reuse
/// `mark_played`/`update_playback`.
#[post("/useritems/{id}/userdata")]
pub async fn update_item_user_data(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
    Json(update): Json<api::UpdateUserItemDataDto>,
) -> Result<impl IntoResponse> {
    handle_update_item_user_data(state, user, id, update).await
}

#[post("/users/{user_id}/items/{id}/userdata")]
pub async fn update_item_user_data_legacy(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
    Json(update): Json<api::UpdateUserItemDataDto>,
) -> Result<impl IntoResponse> {
    handle_update_item_user_data(state, user, id, update).await
}

/// A user's data on one item (`GET /UserItems/{id}/UserData`), as Jellyfin
/// 10.9+ serves it; an admin or API key may name another user.
#[get("/useritems/{id}/userdata")]
pub async fn get_item_user_data(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    item_user_data(state, user, id).await
}

#[get("/users/{user_id}/items/{id}/userdata")]
pub async fn get_item_user_data_legacy(
    State(state): State<AppState>,
    _session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    item_user_data(state, user, id).await
}

async fn item_user_data(
    state: AppState,
    user: User,
    id: Uuid,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    // A series' or season's unplayed count and played percentage are the
    // named user's, as in the item's own UserData.
    let media = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            id: Some(vec![media.id]),
            include_user_state: true,
            user_id: Some(user.id),
            ..Default::default()
        },
    )
    .await?
    .records
    .into_iter()
    .next()
    .unwrap_or(media);
    let ms = db::UserMediaState::get_or_new(
        &state
            .ctx
            .db,
        &user,
        &media,
    )
    .await?;
    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

/// Shared by the modern and legacy `userdata` routes above.
async fn handle_update_item_user_data(
    state: AppState,
    user: User,
    id: Uuid,
    update: api::UpdateUserItemDataDto,
) -> Result<impl IntoResponse> {
    let media =
        MediaResolveService::resolve_playable_item(id, UserId(user.id), &state.ctx)
            .await?
            .context_not_found("not found")?;
    if let Some(rating) = update.rating {
        db::UserRating::try_from(rating)
            .context_bad_request("rating must be between 0 and 10")?;
    }
    if update
        .playback_position_ticks
        .is_some_and(|t| t < 0)
    {
        return Err(anyhow::anyhow!(
            "PlaybackPositionTicks must not be negative"
        ))
        .context_bad_request("PlaybackPositionTicks must not be negative");
    }
    if update
        .play_count
        .is_some_and(|c| c < 0)
    {
        return Err(anyhow::anyhow!("PlayCount must not be negative"))
            .context_bad_request("PlayCount must not be negative");
    }

    let ms = db::UserMediaState::apply_update(
        &state
            .ctx
            .db,
        &user,
        &media,
        &update,
    )
    .await?;

    if let Some(played) = update.played {
        state
            .ctx
            .signals
            .emit(if played {
                Event::MarkPlayed(MarkPlayedInfo {
                    user_id: user.id,
                    media_id: media.id,
                })
            } else {
                Event::MarkUnplayed(MarkUnplayedInfo {
                    user_id: user.id,
                    media_id: media.id,
                })
            });
    }
    if let Some(favorite) = update.is_favorite {
        state
            .ctx
            .signals
            .emit(if favorite {
                Event::MarkFavorite(MarkFavoriteInfo {
                    user_id: user.id,
                    media_id: media.id,
                })
            } else {
                Event::UnmarkFavorite(UnmarkFavoriteInfo {
                    user_id: user.id,
                    media_id: media.id,
                })
            });
    }
    if update
        .rating
        .is_some()
        || update
            .likes
            .is_some()
    {
        state
            .ctx
            .signals
            .emit(Event::Rating(RatingInfo {
                user_id: user.id,
                media_id: media.id,
                rating: ms
                    .rating
                    .map(|r| r as f32),
            }));
    }
    // Jellyfin tells clients about every user-data save but playback progress,
    // so a resume position cleared on one client leaves the others' Continue
    // Watching too.
    if update
        .played
        .is_none()
        && update
            .is_favorite
            .is_none()
        && update
            .rating
            .is_none()
        && update
            .likes
            .is_none()
    {
        state
            .ctx
            .signals
            .emit(Event::UserDataSaved(UserDataSavedInfo {
                user_id: user.id,
                media_id: media.id,
            }));
    }

    Ok(Json(api::db_state_to_dto(ms, &media)).into_response())
}

#[get("/users/{user_id}/groupingoptions")]
pub async fn users_groupingoptions(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(Json::<Vec<api::SpecialViewOptionDto>>(vec![]))
}

/// Refuses a name that another user already has, ignoring case, as Jellyfin's
/// `UserManager.CreateUserAsync` and `RenameUser` do. `except` is the user
/// being renamed, who may change the case of their own name.
async fn require_username_available(
    db: &sqlx::SqlitePool,
    name: &str,
    except: Option<Uuid>,
) -> Result<()> {
    if let Some(existing) = User::get_by_username(db, name).await?
        && Some(existing.id) != except
    {
        return Err(anyhow::anyhow!("username taken")).context_bad_request(&format!(
            "A user with the name '{name}' already exists."
        ));
    }
    Ok(())
}

#[post("/users/new")]
pub async fn create_user(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Json(payload): Json<api::CreateUserByName>,
) -> Result<impl IntoResponse> {
    let password = payload
        .password
        .as_deref()
        .unwrap_or("");
    let name = payload
        .name
        .into_inner();
    require_username_available(
        &state
            .ctx
            .db,
        &name,
        None,
    )
    .await?;
    let mut user = User::new_with_password(String::new(), name, password, None)?;
    user.save(
        &state
            .ctx
            .db,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(Event::UserUpdated(UserUpdatedInfo { user_id: user.id }));
    Ok((
        StatusCode::OK,
        Json(
            user_dto(
                &state
                    .ctx
                    .db,
                &state
                    .ctx
                    .config
                    .data_dir,
                user,
            )
            .await?,
        ),
    )
        .into_response())
}

#[delete("/users/{user_id}")]
pub async fn delete_user(
    State(state): State<AppState>,
    session: auth::AdminSession,
    Path(user_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    if user_id
        == session
            .user
            .id
    {
        return Err(anyhow::anyhow!("Cannot delete yourself")
            .context_bad_request("cannot delete own account"));
    }
    db::User::delete(
        &state
            .ctx
            .db,
        &user_id,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(Event::UserDeleted(UserDeletedInfo { user_id }));
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[post("/users/{user_id}/password")]
pub async fn change_password(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(user_id): Path<Uuid>,
    Json(payload): Json<api::UpdateUserPassword>,
) -> Result<impl IntoResponse> {
    require_self_or_admin(user_id, &session)?;

    let mut user = db::User::get_by_id(
        &state
            .ctx
            .db,
        &user_id,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("User not found"))?;

    if user_id
        == session
            .user
            .id
        && !session
            .user
            .is_admin
    {
        let current = payload
            .current_pw
            .as_deref()
            .unwrap_or("");
        if !user.verify_password(current)? {
            return Err(anyhow::anyhow!("Current password is incorrect")
                .context_unauthorized("invalid password"));
        }
    }

    let new_pw = payload
        .new_pw
        .as_deref()
        .unwrap_or("");
    user.set_password(new_pw)?;
    user.save(
        &state
            .ctx
            .db,
    )
    .await?;

    db::auth::Device::delete_all_for_user(
        &state
            .ctx
            .db,
        &user_id,
        Some(
            session
                .device
                .access_token
                .expose(),
        ),
    )
    .await?;
    if let Err(e) = db::ActivityLog::insert(
        &state
            .ctx
            .db,
        &session
            .user
            .id,
        &session
            .user
            .username,
        "password_changed",
        Some(&user_id),
        Some(&user.username),
        Some(
            &session
                .device
                .id,
        ),
        Some(
            &session
                .device
                .name,
        ),
        None,
        None,
    )
    .await
    {
        tracing::warn!("failed to log password_changed activity: {e}");
    }

    state
        .ctx
        .signals
        .emit(Event::UserUpdated(UserUpdatedInfo { user_id }));
    state
        .ctx
        .signals
        .emit(Event::SessionsChanged);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Reads a posted policy, which replaces the stored one: what it leaves out
/// goes back to its default, as in Jellyfin. Two exceptions:
/// - Without the provider ids it is refused, as Jellyfin does. A client that
///   sends only what it changes would reset everything else.
/// - Remux's own fields are kept when they are left out. Jellyfin clients don't
///   know them, and saving a user there would lift its filters. An empty filter
///   clears one.
fn read_policy(
    body: serde_json::Value,
    stored: Option<&api::UserPolicy>,
) -> Result<api::UserPolicy> {
    for id in ["AuthenticationProviderId", "PasswordResetProviderId"] {
        if body[id]
            .as_str()
            .is_none_or(str::is_empty)
        {
            return Err(anyhow::anyhow!("{id} is missing"))
                .context_bad_request("The policy is incomplete.");
        }
    }
    let left_out = |field: &str| {
        body.get(field)
            .is_none()
    };
    let keep_filter_rules = left_out("FilterRules");
    let keep_stream_filter = left_out("StreamFilter");
    let keep_remote_search = left_out("EnableRemoteSearch");
    let mut policy: api::UserPolicy =
        serde_json::from_value(body).context_bad_request("Invalid policy")?;
    if let Some(stored) = stored {
        if keep_filter_rules {
            policy.filter_rules = stored
                .filter_rules
                .clone();
        }
        if keep_stream_filter {
            policy.stream_filter = stored
                .stream_filter
                .clone();
        }
        if keep_remote_search {
            policy.enable_remote_search = stored.enable_remote_search;
        }
    }
    policy
        .filter_rules
        .take_if(|f| {
            f.groups
                .is_empty()
        });
    policy
        .stream_filter
        .take_if(|f| {
            f.rules
                .is_empty()
        });
    Ok(policy)
}

#[post("/users/{user_id}/policy")]
pub async fn update_user_policy(
    State(state): State<AppState>,
    _session: auth::AdminSession,
    Path(user_id): Path<Uuid>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse> {
    let mut user = db::User::get_by_id(
        &state
            .ctx
            .db,
        &user_id,
    )
    .await?
    .context_not_found("User not found")?;
    let policy = read_policy(
        body,
        user.policy
            .as_ref()
            .map(|p| &p.0),
    )?;
    // Both as in Jellyfin: someone has to be able to manage the server.
    if user.is_admin && !policy.is_administrator {
        let admins: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE is_admin = 1")
                .fetch_one(
                    &state
                        .ctx
                        .db,
                )
                .await?;
        if admins <= 1 {
            return Err(anyhow::anyhow!("the last administrator").context_forbidden(
                "There must be at least one user with administrative access.",
            ));
        }
    }
    // Jellyfin lets a disabled user be made an administrator, who would then count
    // as the one that is left.
    if (user.is_admin || policy.is_administrator) && policy.is_disabled {
        return Err(anyhow::anyhow!("disabling an administrator")
            .context_forbidden("Administrators cannot be disabled."));
    }
    user.is_admin = policy.is_administrator;
    user.policy = Some(sqlx::types::Json(policy));
    user.save(
        &state
            .ctx
            .db,
    )
    .await?;
    state
        .ctx
        .signals
        .emit(Event::UserUpdated(UserUpdatedInfo { user_id }));
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[post("/users/{user_id}")]
pub async fn update_user(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(user_id): Path<Uuid>,
    payload: std::result::Result<Json<api::UserDto>, JsonRejection>,
) -> Result<impl IntoResponse> {
    let Json(payload) = payload.context_bad_request("Invalid user")?;
    require_self_or_admin(user_id, &session)?;
    let mut user = db::User::get_by_id(
        &state
            .ctx
            .db,
        &user_id,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("User not found"))?;
    let username = Username::try_new(payload.name)
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context_bad_request("Invalid username")?;
    require_username_available(
        &state
            .ctx
            .db,
        &username,
        Some(user.id),
    )
    .await?;
    user.username = username.into_inner();
    if let Some(mut config) = payload.configuration {
        if force_default_view_order(
            &state
                .ctx
                .db,
        )
        .await
        {
            config.ordered_views = user
                .configuration
                .as_ref()
                .map(|c| {
                    c.ordered_views
                        .clone()
                })
                .unwrap_or_default();
        }
        config.keep_remux_extension_from(
            user.configuration
                .as_ref()
                .map(|c| &c.0),
        );
        user.configuration = Some(sqlx::types::Json(config));
    }
    let languages_before = active_metadata_languages(&state).await;
    user.save(
        &state
            .ctx
            .db,
    )
    .await?;
    after_metadata_language_change(&state, &languages_before).await;
    state
        .ctx
        .signals
        .emit(Event::UserUpdated(UserUpdatedInfo { user_id }));
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ===== Route aliases (same handler, different path) =====

#[get("/users/public")]
pub async fn users_public() -> Result<impl IntoResponse> {
    Ok(Json::<Vec<api::UserDto>>(vec![]).into_response())
}

#[get("/users/{user_id}", response = crate::api::UserDto)]
pub async fn users_get_by_id(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path(user_id): Path<Uuid>,
) -> Result<impl IntoResponse> {
    if user_id
        == session
            .user
            .id
    {
        return Ok(Json(
            user_dto(
                &state
                    .ctx
                    .db,
                &state
                    .ctx
                    .config
                    .data_dir,
                session.user,
            )
            .await?,
        )
        .into_response());
    }
    if !session
        .user
        .is_admin
    {
        return Err(anyhow::anyhow!("Forbidden").context_unauthorized("forbidden"));
    }
    let user = db::User::get_by_id(
        &state
            .ctx
            .db,
        &user_id,
    )
    .await?
    .ok_or_else(|| {
        anyhow::anyhow!("User not found").context_not_found("user not found")
    })?;
    Ok(Json(
        user_dto(
            &state
                .ctx
                .db,
            &state
                .ctx
                .config
                .data_dir,
            user,
        )
        .await?,
    )
    .into_response())
}

#[get("/users/{user_id}/items/{id}", response = crate::api::BaseItemDto)]
pub async fn users_items_get(
    State(state): State<AppState>,
    session: auth::AuthSession,
    target: auth::TargetUser,
    Path((_user_id, id)): Path<(Uuid, Uuid)>,
    Query(q): Query<api::GetItemsQuery>,
    Query(single): Query<super::items::SingleItemQuery>,
) -> Result<impl IntoResponse> {
    items_get(
        State(state),
        session,
        target,
        Path(id),
        Query(q),
        Query(single),
    )
    .await
}

#[get("/users/{user_id}/items", response = crate::api::BaseItemDtoQueryResult)]
pub async fn users_items(
    State(state): State<AppState>,
    session: auth::AuthSession,
    target: auth::TargetUser,
    Query(q): Query<api::GetItemsQuery>,
) -> Result<impl IntoResponse> {
    items(State(state), session, target, Query(q)).await
}

#[get("/users/{user_id}/items/latest", response = Vec<crate::api::BaseItemDto>)]
pub async fn users_items_latest(
    State(state): State<AppState>,
    session: auth::AuthSession,
    target: auth::TargetUser,
    Query(q): Query<api::ItemsLatestQuery>,
) -> Result<impl IntoResponse> {
    items_flat(State(state), session, target, Query(q)).await
}

#[query]
pub struct UserViewsQuery {
    pub(crate) include_hidden: Option<bool>,
}

/// The userview population in default (admin-controlled) order: promoted,
/// non-childless Collection/Folder rows the given policy allows and
/// `excluded_view_ids` doesn't hide, sorted by `DisplayOrder` (the `media.
/// sort_order` column, e.g. dashboard drag-reorder) — what a user with no
/// `OrderedViews` override sees, and also what a saved override is diffed
/// against so a verbatim restatement of it can collapse back to "no
/// override" (see `normalize_ordered_views`) instead of freezing the order
/// against future admin changes.
///
/// Returns the ordered rows plus whether a synthetic Live TV view belongs
/// at the end (any enabled TV channels exist) — callers append `
/// livetv_view_id()`/`livetv_view_item()` themselves since one wants ids,
/// the other full DTOs.
async fn default_userviews(
    db: &sqlx::SqlitePool,
    user_id: Uuid,
    policy: Option<&api::UserPolicy>,
    excluded_view_ids: Option<&[Uuid]>,
) -> Result<(Vec<db::Media>, bool)> {
    // When the policy restricts folder access, scope the DB query to only those
    // views — this avoids counting children for every promoted collection.
    let enabled_view_ids: Option<Vec<Uuid>> = policy.and_then(|pol| {
        if !pol.enable_all_folders
            && !pol
                .enabled_folders
                .is_empty()
        {
            Some(
                pol.enabled_folders
                    .iter()
                    .filter_map(|s| Uuid::parse_str(s).ok())
                    .collect(),
            )
        } else {
            None
        }
    });

    let library_filter = db::MediaFilter {
        kind: Some(vec![db::MediaKind::Collection, db::MediaKind::Folder]),
        id: enabled_view_ids.clone(),
        exclude_ids: excluded_view_ids.map(|ids| ids.to_vec()),
        promoted: Some(true),
        exclude_childless: true,
        user_id: Some(user_id),
        sort_by: vec![api::ItemSortBy::DisplayOrder],
        sort_order: vec![api::SortOrder::Ascending],
        policy_filter: policy
            .and_then(|p| {
                p.filter_rules
                    .as_ref()
            })
            .cloned(),
        ..Default::default()
    };
    let channel_filter = db::MediaFilter {
        kind: Some(vec![db::MediaKind::TvChannel]),
        enabled: Some(true),
        ..Default::default()
    };
    let (library_result, channel_result) = tokio::join!(
        db::Media::get_by_filter(db, &library_filter),
        db::Media::get_by_filter(db, &channel_filter),
    );

    let mut libraries = library_result?.records;

    // Safety net: reuse the same ID sets that were pushed into the DB query.
    if let Some(allowed) = &enabled_view_ids {
        libraries.retain(|m| allowed.contains(&m.id));
    }
    if let Some(excluded) = excluded_view_ids {
        libraries.retain(|m| !excluded.contains(&m.id));
    }

    let has_channels = !channel_result?
        .records
        .is_empty();
    Ok((libraries, has_channels))
}

async fn force_default_view_order(db: &sqlx::SqlitePool) -> bool {
    db::Settings::get_config_or_default(db)
        .await
        .force_default_view_order
        .unwrap_or(false)
}

/// User DTOs whose `Configuration.OrderedViews` matches what `/userviews`
/// returns: with `ForceDefaultViewOrder` on, the saved override is replaced
/// (in the response only) by the admin's default order, so clients that sort
/// locally by it agree with the server. Ids use the same simple (no-dash)
/// form as `/userviews` items. The order is computed per user, since smart
/// collections and empty-collection pruning depend on the user.
pub(crate) async fn user_dtos(
    db: &sqlx::SqlitePool,
    data_dir: &std::path::Path,
    users: Vec<db::User>,
) -> Result<Vec<api::UserDto>> {
    let force = force_default_view_order(db).await;
    let mut dtos = Vec::with_capacity(users.len());
    for user in users {
        let order = if force {
            let excluded: Vec<Uuid> = user
                .configuration
                .as_ref()
                .map(|c| {
                    c.my_media_excludes
                        .iter()
                        .filter_map(|s| Uuid::parse_str(s).ok())
                        .collect()
                })
                .unwrap_or_default();
            let (libraries, _) = default_userviews(
                db,
                user.id,
                user.policy
                    .as_deref(),
                (!excluded.is_empty()).then_some(excluded.as_slice()),
            )
            .await?;
            Some(
                libraries
                    .into_iter()
                    .map(|m| {
                        m.id.simple()
                            .to_string()
                    })
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let mut dto = api::db_user_to_dto(data_dir, user);
        if let (Some(order), Some(cfg)) = (
            order,
            dto.configuration
                .as_mut(),
        ) {
            cfg.ordered_views = order;
        }
        dtos.push(dto);
    }
    Ok(dtos)
}

pub(crate) async fn user_dto(
    db: &sqlx::SqlitePool,
    data_dir: &std::path::Path,
    user: db::User,
) -> Result<api::UserDto> {
    Ok(user_dtos(db, data_dir, vec![user])
        .await?
        .remove(0))
}

/// If `payload.ordered_views` (once parsed) is exactly the default order
/// `target_id` would currently get with no override — see
/// `default_userviews` — clear it to empty instead of persisting it
/// verbatim. Otherwise a save that merely restates today's default (e.g. a
/// client re-posting its full config unprompted) would freeze that user
/// out of any order the admin sets later, since a non-empty `OrderedViews`
/// always wins over the live default in `userviews`.
///
/// `OrderedViews` is a *priority* list, not a required full permutation —
/// `userviews` puts listed ids first (in listed order) and leaves every
/// other row in its existing default relative order via a stable sort. So
/// a partial list, one with unparseable/unknown entries, or one that omits
/// the synthetic Live TV id can still produce an *effective* order
/// identical to the default even though it isn't the same list — this
/// compares effective order (by literally applying the same stable sort
/// `userviews` uses), not the raw posted list, so all of those still
/// collapse to "no override" too.
async fn normalize_ordered_views(
    db: &sqlx::SqlitePool,
    target_id: Uuid,
    payload: &mut api::UserConfiguration,
) -> Result<()> {
    // While the default order is forced, clients echo that forced order back
    // when saving unrelated preferences. Keep the stored personal order so it
    // is still there once forcing is turned off.
    if force_default_view_order(db).await {
        payload.ordered_views = db::User::get_by_id(db, &target_id)
            .await?
            .and_then(|u| u.configuration)
            .map(|c| {
                c.0.ordered_views
            })
            .unwrap_or_default();
        return Ok(());
    }
    if payload
        .ordered_views
        .is_empty()
    {
        return Ok(());
    }
    let posted: Vec<Uuid> = payload
        .ordered_views
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();

    let target_policy = db::User::get_by_id(db, &target_id)
        .await?
        .and_then(|u| u.policy)
        .map(|p| p.0);
    let excluded_view_ids: Vec<Uuid> = payload
        .my_media_excludes
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    let excluded =
        (!excluded_view_ids.is_empty()).then_some(excluded_view_ids.as_slice());

    // The synthetic Live TV view is appended after userviews' sort step
    // regardless of where (or whether) it appears in `posted`, so it never
    // affects whether an override actually changes anything — left out of
    // this comparison entirely rather than tacked onto both sides.
    let (libraries, _has_channels) =
        default_userviews(db, target_id, target_policy.as_ref(), excluded).await?;
    let default_ids: Vec<Uuid> = libraries
        .into_iter()
        .map(|m| m.id)
        .collect();

    let mut effective = default_ids.clone();
    effective.sort_by_key(|id| {
        posted
            .iter()
            .position(|p| p == id)
            .unwrap_or(usize::MAX)
    });

    if effective == default_ids {
        payload.ordered_views = Vec::new();
    }
    Ok(())
}

#[get("/userviews", response = crate::api::BaseItemDtoQueryResult)]
pub async fn userviews(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<UserViewsQuery>,
) -> Result<impl IntoResponse> {
    user_views(&state, &user, &session.device, q).await
}

/// `user`'s library views, patched for the calling `device`'s client.
pub(crate) async fn user_views(
    state: &AppState,
    user: &db::User,
    device: &auth::Device,
    q: UserViewsQuery,
) -> Result<Json<api::BaseItemDtoQueryResult>> {
    let config = user
        .configuration
        .as_deref();
    let policy = user
        .policy
        .as_deref();

    // Push hidden-view exclusions into the query so their children are never counted.
    let excluded_view_ids: Option<Vec<Uuid>> = if q.include_hidden != Some(true) {
        config.and_then(|cfg| {
            if !cfg
                .my_media_excludes
                .is_empty()
            {
                Some(
                    cfg.my_media_excludes
                        .iter()
                        .filter_map(|s| Uuid::parse_str(s).ok())
                        .collect(),
                )
            } else {
                None
            }
        })
    } else {
        None
    };

    let (mut libraries, has_channels) = default_userviews(
        &state
            .ctx
            .db,
        user.id,
        policy,
        excluded_view_ids.as_deref(),
    )
    .await?;

    // Stable-sort by OrderedViews: configured IDs come first in their saved
    // order; any remaining views follow in their original DB order.
    let force_default_order = force_default_view_order(
        &state
            .ctx
            .db,
    )
    .await;
    if let Some(cfg) = config.filter(|_| !force_default_order) {
        if !cfg
            .ordered_views
            .is_empty()
        {
            let ordered: Vec<Uuid> = cfg
                .ordered_views
                .iter()
                .filter_map(|s| Uuid::parse_str(s).ok())
                .collect();
            libraries.sort_by_key(|m| {
                ordered
                    .iter()
                    .position(|id| *id == m.id)
                    .unwrap_or(usize::MAX)
            });
        }
    }

    // Library, collection and folder names in the reader's metadata language.
    let translations = user
        .translations(
            &state
                .ctx
                .db,
            &libraries,
        )
        .await;
    let mut items = libraries
        .into_iter()
        .map(|m| api::db_media_to_item(m, false, &translations))
        .collect::<Vec<api::BaseItemDto>>();

    // Inject a synthetic Live TV view if any enabled channels exist
    if has_channels {
        items.push(livetv_view_item());
    }

    let count = items.len() as i64;
    let result = ItemsQueryResultBuilder::with_dtos(user, device, items, count)
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await;
    Ok(Json(api::BaseItemDtoQueryResult {
        items: result.items,
        total_record_count: result.total_count,
        ..Default::default()
    }))
}

#[get("/userviews/groupingoptions")]
pub async fn userviews_groupingoptions(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    let filter = db::MediaFilter {
        kind: Some(vec![db::MediaKind::Collection, db::MediaKind::Folder]),
        promoted: Some(true),
        ..Default::default()
    };
    let items = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &filter,
    )
    .await?
    .records
    .into_iter()
    .map(|m| remux_sdks::remux::SpecialViewOptionDto {
        name: Some(
            m.title
                .clone(),
        ),
        id: Some(m.id.to_string()),
    })
    .collect::<Vec<_>>();

    Ok(Json(items))
}

#[get("/users/{user_id}/views", response = crate::api::BaseItemDtoQueryResult)]
pub async fn users_views(
    State(state): State<AppState>,
    session: auth::AuthSession,
    target: auth::TargetUser,
    Query(q): Query<UserViewsQuery>,
) -> Result<impl IntoResponse> {
    userviews(State(state), session, target, Query(q)).await
}

async fn resume_items(
    state: AppState,
    user: &db::User,
    device: &auth::Device,
    resume_q: api::ResumeItemsQuery,
) -> Result<Json<serde_json::Value>> {
    let exclude_active_sessions = resume_q
        .exclude_active_sessions
        .unwrap_or(false);
    let mut q = api::GetItemsQuery::from(resume_q);
    q.filters = Some(vec![api::ItemFilter::IsResumable]);
    let active_item_ids: Vec<Uuid> = if exclude_active_sessions {
        state
            .ctx
            .sessions
            .get_all()
            .into_iter()
            .filter(|s| s.user_id == user.id && s.is_reported())
            .map(|s| s.item_id)
            .collect()
    } else {
        Vec::new()
    };
    if !active_item_ids.is_empty() {
        q.exclude_ids
            .get_or_insert_with(Vec::new)
            .extend(
                active_item_ids
                    .iter()
                    .copied(),
            );
    }
    let limit = *q
        .limit
        .get_or_insert(50);
    let start = q
        .start_index
        .unwrap_or(0);
    q.sort_by
        .get_or_insert(vec![api::ItemSortBy::DatePlayed]);
    q.sort_order
        .get_or_insert(vec![api::SortOrder::Descending]);
    let config = db::Settings::get_config_or_default(
        &state
            .ctx
            .db,
    )
    .await;
    let unified = config
        .enable_next_up_in_continue_watching
        .unwrap_or(false)
        && q.get_requested_item_types()
            .contains(&api::MediaType::Episode);
    let mut query = q.clone();
    if unified {
        query.start_index = None;
        query.limit = Some(start.saturating_add(limit));
        // The merged feed uses activity order, so the bounded prefix must too.
        query.sort_by = Some(vec![api::ItemSortBy::DatePlayed]);
        query.sort_order = Some(vec![api::SortOrder::Descending]);
    }
    let result = get_items(state.clone(), user, device, query, true)
        .await?
        .with_permissions()
        .with_client_patches()
        .build(
            &state
                .ctx
                .db,
        )
        .await;
    let mut total = result.total_count;
    let mut items = result.items;
    if unified {
        let represented = db::Media::resumable_series_ids(
            &state
                .ctx
                .db,
            user.id,
        )
        .await?;
        let mut query = q.clone();
        query.enable_resumable = Some(false);
        let now = chrono::Utc::now();
        let candidates = next_up_candidates(&state, user.id, &query).await?;
        let activity: HashMap<Uuid, chrono::DateTime<chrono::Utc>> = candidates
            .into_iter()
            .filter(|(media, _)| {
                !active_item_ids.contains(&media.id)
                    && media
                        .released_at
                        .is_some_and(|date| date.and_utc() <= now)
                    && media
                        .grandparent_id
                        .is_some_and(|id| !represented.contains(&id))
                    && q.ids
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&media.id))
            })
            .map(|(media, date)| (media.id, date))
            .collect();
        if !activity.is_empty() {
            // Reuse normal request scope, policy, user data and image handling.
            query.ids = Some(
                activity
                    .keys()
                    .copied()
                    .collect(),
            );
            query.filters = None;
            // DatePlayed queries start from playback history and omit untouched
            // episodes. Ordering is applied after the merge, not during lookup.
            query.sort_by = Some(vec![api::ItemSortBy::IndexNumber]);
            query.sort_order = Some(vec![api::SortOrder::Ascending]);
            query.include_item_types = Some(vec![api::MediaType::Episode]);
            query.start_index = None;
            query.limit = Some(activity.len() as u32);
            query.strict_item_filters = true;
            if let Some(term) = query
                .search_term
                .as_mut()
            {
                if !term.starts_with("local:") {
                    *term = format!("local:{term}");
                }
            }
            let next_up = get_items(state.clone(), user, device, query, false)
                .await?
                .with_permissions()
                .with_client_patches()
                .build(
                    &state
                        .ctx
                        .db,
                )
                .await
                .items;
            if q.enable_total_record_count
                .unwrap_or(true)
            {
                total += next_up.len() as i64;
            }
            items.extend(next_up);
        }
        items.sort_by_key(|item| {
            std::cmp::Reverse((
                activity
                    .get(&item.id)
                    .copied()
                    .or_else(|| {
                        item.user_data
                            .as_ref()
                            .and_then(|data| data.last_played_date)
                    }),
                item.id,
            ))
        });
        items = items
            .into_iter()
            .skip(start as usize)
            .take(limit as usize)
            .collect();
    }
    Ok(Json(serde_json::json!({
        "Items": super::items::serialize_item_list(&items, q.fields.as_deref()),
        "TotalRecordCount": total,
        "StartIndex": start,
    })))
}

#[get("/users/{user_id}/items/resume", response = crate::api::BaseItemDtoQueryResult)]
pub async fn users_items_resume(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<api::ResumeItemsQuery>,
) -> Result<impl IntoResponse> {
    resume_items(state, &user, &session.device, q).await
}

#[get("/users/{user_id}/items/similar")]
pub async fn users_items_similar(
    State(state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    mock_items(State(state)).await
}

#[get("/users/{user_id}/intros")]
pub async fn users_intros(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(Json(api::BaseItemDtoQueryResult::default()))
}

#[get("/users/{user_id}/items/{id}/intros")]
pub async fn users_items_intros(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((_user_id, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    crate::api::intro::get_intros_inner(state, session, id).await
}

#[get("/users/{user_id}/items/{id}/localtrailers")]
pub async fn users_items_local_trailers(
    State(state): State<AppState>,
    session: auth::AuthSession,
    Path((_user_id, id)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse> {
    crate::api::items::local_trailers_inner(state, session, id).await
}

#[get("/useritems/resume")]
pub async fn useritems_resume(
    State(state): State<AppState>,
    session: auth::AuthSession,
    auth::TargetUser(user): auth::TargetUser,
    Query(q): Query<api::ResumeItemsQuery>,
) -> Result<impl IntoResponse> {
    resume_items(state, &user, &session.device, q).await
}

#[post("/users/forgotpassword")]
pub async fn forgot_password() -> impl IntoResponse {
    Json(serde_json::json!({
        "Action": "ContactAdmin",
        "PinFile": null,
        "PinExpirationDate": null,
    }))
}

// ===== User avatar endpoints =====

fn avatar_path(data_dir: &std::path::Path, user_id: &Uuid) -> std::path::PathBuf {
    data_dir
        .join("meta")
        .join("avatars")
        .join(user_id.to_string())
}

pub fn user_has_avatar(data_dir: &std::path::Path, user_id: &Uuid) -> bool {
    avatar_path(data_dir, user_id).exists()
}

async fn upload_avatar_for(
    data_dir: &std::path::Path,
    user_id: &Uuid,
    image: crate::api::image::JellyfinImage,
) -> anyhow::Result<()> {
    let path = avatar_path(data_dir, user_id);
    tokio::fs::create_dir_all(
        path.parent()
            .unwrap(),
    )
    .await
    .context("failed to create avatars directory")?;
    tokio::fs::write(&path, &image.bytes)
        .await
        .context("failed to write avatar file")?;
    Ok(())
}

async fn delete_avatar_for(
    data_dir: &std::path::Path,
    user_id: &Uuid,
) -> anyhow::Result<()> {
    let path = avatar_path(data_dir, user_id);
    if path.exists() {
        tokio::fs::remove_file(&path)
            .await
            .context("failed to delete avatar file")?;
    }
    Ok(())
}

async fn serve_avatar_for(
    data_dir: std::path::PathBuf,
    user_id: Uuid,
) -> Result<impl IntoResponse> {
    let path = avatar_path(&data_dir, &user_id);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| {
            anyhow::anyhow!("avatar not found").context_not_found("avatar not found")
        })?;
    let content_type = crate::api::image::detect_content_type(&bytes);
    Ok(([(header::CONTENT_TYPE, content_type)], bytes).into_response())
}

// --- GET (no auth required — matches Jellyfin behaviour) ---

#[derive(::schemars::JsonSchema, Deserialize)]
pub struct UserImageQuery {
    #[serde(rename = "userId", alias = "user_id")]
    user_id: Option<Uuid>,
    tag: Option<String>,
}

#[get("/userimage")]
pub async fn get_user_image(
    State(state): State<AppState>,
    Query(q): Query<UserImageQuery>,
) -> Result<impl IntoResponse> {
    let uid = q
        .user_id
        .or_else(|| {
            q.tag
                .as_deref()
                .and_then(|t| Uuid::parse_str(t).ok())
        })
        .context_bad_request("userId required")?;
    serve_avatar_for(
        state
            .ctx
            .config
            .data_dir
            .clone(),
        uid,
    )
    .await
}

#[get("/users/{user_id}/images/{image_type}")]
pub async fn get_user_image_by_id(
    State(state): State<AppState>,
    Path((user_id, _image_type)): Path<(Uuid, String)>,
) -> Result<impl IntoResponse> {
    serve_avatar_for(
        state
            .ctx
            .config
            .data_dir
            .clone(),
        user_id,
    )
    .await
}

#[get("/users/{user_id}/images/{image_type}/{index}")]
pub async fn get_user_image_by_id_indexed(
    State(state): State<AppState>,
    Path((user_id, _image_type, _index)): Path<(Uuid, String, usize)>,
) -> Result<impl IntoResponse> {
    serve_avatar_for(
        state
            .ctx
            .config
            .data_dir
            .clone(),
        user_id,
    )
    .await
}

// --- POST (upload) ---

#[post("/userimage")]
pub async fn upload_user_image(
    State(state): State<AppState>,
    session: auth::AuthSession,
    image: crate::api::image::JellyfinImage,
) -> Result<impl IntoResponse> {
    upload_avatar_for(
        &state
            .ctx
            .config
            .data_dir,
        &session
            .user
            .id,
        image,
    )
    .await
    .context_internal("failed to save avatar")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[post("/users/{user_id}/images/{image_type}")]
pub async fn upload_user_image_legacy(
    State(state): State<AppState>,
    // Only that user or an admin, and only a user that exists.
    auth::TargetUser(user): auth::TargetUser,
    Path((_, _image_type)): Path<(Uuid, String)>,
    image: crate::api::image::JellyfinImage,
) -> Result<impl IntoResponse> {
    upload_avatar_for(
        &state
            .ctx
            .config
            .data_dir,
        &user.id,
        image,
    )
    .await
    .context_internal("failed to save avatar")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[post("/users/{user_id}/images/{image_type}/{index}")]
pub async fn upload_user_image_indexed(
    State(state): State<AppState>,
    // Only that user or an admin, and only a user that exists.
    auth::TargetUser(user): auth::TargetUser,
    Path((_, _image_type, _index)): Path<(Uuid, String, usize)>,
    image: crate::api::image::JellyfinImage,
) -> Result<impl IntoResponse> {
    upload_avatar_for(
        &state
            .ctx
            .config
            .data_dir,
        &user.id,
        image,
    )
    .await
    .context_internal("failed to save avatar")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// --- DELETE ---

#[delete("/userimage")]
pub async fn delete_user_image(
    State(state): State<AppState>,
    session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    delete_avatar_for(
        &state
            .ctx
            .config
            .data_dir,
        &session
            .user
            .id,
    )
    .await
    .context_internal("failed to delete avatar")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[delete("/users/{user_id}/images/{image_type}")]
pub async fn delete_user_image_legacy(
    State(state): State<AppState>,
    // Only that user or an admin, and only a user that exists.
    auth::TargetUser(user): auth::TargetUser,
    Path((_, _image_type)): Path<(Uuid, String)>,
) -> Result<impl IntoResponse> {
    delete_avatar_for(
        &state
            .ctx
            .config
            .data_dir,
        &user.id,
    )
    .await
    .context_internal("failed to delete avatar")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[delete("/users/{user_id}/images/{image_type}/{index}")]
pub async fn delete_user_image_indexed(
    State(state): State<AppState>,
    // Only that user or an admin, and only a user that exists.
    auth::TargetUser(user): auth::TargetUser,
    Path((_, _image_type, _index)): Path<(Uuid, String, usize)>,
) -> Result<impl IntoResponse> {
    delete_avatar_for(
        &state
            .ctx
            .config
            .data_dir,
        &user.id,
    )
    .await
    .context_internal("failed to delete avatar")?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[get("/auth/providers")]
pub async fn get_auth_providers(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(Json(Vec::<serde_json::Value>::new()))
}

#[get("/auth/passwordresetproviders")]
pub async fn get_password_reset_providers(
    State(_state): State<AppState>,
    _session: auth::AuthSession,
) -> Result<impl IntoResponse> {
    Ok(Json(Vec::<serde_json::Value>::new()))
}

#[cfg(test)]
mod e2e_tests {
    use super::*;
    use crate::integration_test::{
        AUTH_HEADER, auth_header_with_token, authenticated_server, insert_test_source,
        new_test_server,
    };
    use http::header::HeaderValue;
    use serde_json::json;

    const OTHER_DEVICE: &str = "MediaBrowser Client=\"Test\", Device=\"Other\", DeviceId=\"other-device\", Version=\"1.0.0\"";

    async fn sign_in(
        server: &axum_test::TestServer,
        auth_header: &'static str,
    ) -> String {
        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(auth_header),
            )
            .json(&json!({ "Username": "test", "Pw": "test" }))
            .await;
        resp.assert_status_ok();
        resp.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn assert_token_works(server: &axum_test::TestServer, token: &str) {
        server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(token)).unwrap(),
            )
            .await
            .assert_status_ok();
    }

    async fn assert_token_rejected(server: &axum_test::TestServer, token: &str) {
        server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(token)).unwrap(),
            )
            .expect_failure()
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    /// Sequential sign-ins: each one replaces the device's earlier token, as
    /// in Jellyfin and before.
    #[tokio::test]
    async fn sign_in_replaces_the_devices_earlier_token() {
        let (server, _guard, a) = authenticated_server().await;
        let b = sign_in(&server, AUTH_HEADER).await;
        assert_token_rejected(&server, &a).await;
        assert_token_works(&server, &b).await;
    }

    async fn logout(server: &axum_test::TestServer, token: &str) {
        server
            .post("/sessions/logout")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(token)).unwrap(),
            )
            .await
            .assert_status(StatusCode::NO_CONTENT);
    }

    async fn parallel_sign_ins(
        server: &axum_test::TestServer,
        n: usize,
    ) -> Vec<String> {
        futures::future::join_all((0..n).map(|_| sign_in(server, AUTH_HEADER))).await
    }

    /// Several sign-ins from one device at once (a client starting several
    /// components, or retrying) each get their own row and a token that
    /// works, as in Jellyfin, while the token from before them is revoked.
    /// The next sign-in ends them all.
    #[tokio::test]
    async fn overlapping_sign_ins_all_keep_working_tokens() {
        let (server, guard, first) = authenticated_server().await;
        let tokens = parallel_sign_ins(&server, 5).await;
        for token in &tokens {
            assert_token_works(&server, token).await;
        }
        assert_token_rejected(&server, &first).await;
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM devices WHERE id = 'test-device'")
                .fetch_one(
                    &guard
                        .0
                        .db,
                )
                .await
                .unwrap();
        assert_eq!(rows, 5);

        let next = sign_in(&server, AUTH_HEADER).await;
        for token in &tokens {
            assert_token_rejected(&server, token).await;
        }
        assert_token_works(&server, &next).await;
    }

    /// Logging out ends that sign-in only, as in Jellyfin: the device's
    /// overlapping sign-ins keep working.
    #[tokio::test]
    async fn logout_ends_only_its_own_sign_in() {
        let (server, _guard, _first) = authenticated_server().await;
        let tokens = parallel_sign_ins(&server, 2).await;
        logout(&server, &tokens[0]).await;
        assert_token_rejected(&server, &tokens[0]).await;
        assert_token_works(&server, &tokens[1]).await;
        logout(&server, &tokens[1]).await;
        assert_token_rejected(&server, &tokens[1]).await;
    }

    /// Revoking a device ends all of its sign-ins and leaves other devices
    /// alone.
    #[tokio::test]
    async fn revoking_a_device_ends_all_its_sign_ins() {
        let (server, _guard, _first) = authenticated_server().await;
        let tokens = parallel_sign_ins(&server, 3).await;
        let admin = sign_in(&server, OTHER_DEVICE).await;
        server
            .delete("/devices")
            .add_query_param("id", "test-device")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&admin)).unwrap(),
            )
            .await
            .assert_status_success();
        for token in &tokens {
            assert_token_rejected(&server, token).await;
        }
        assert_token_works(&server, &admin).await;
    }

    /// A device with several sign-ins is listed once, in the device list and
    /// in the sessions.
    #[tokio::test]
    async fn device_with_several_sign_ins_is_listed_once() {
        let (server, _guard, _first) = authenticated_server().await;
        let tokens = parallel_sign_ins(&server, 3).await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&tokens[0])).unwrap();
        let devices = server
            .get("/devices")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json::<serde_json::Value>();
        let listed = devices["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["Id"] == "test-device")
            .count();
        assert_eq!(listed, 1, "{devices}");
        let sessions = server
            .get("/sessions")
            .add_header(http::header::AUTHORIZATION, auth)
            .await
            .json::<serde_json::Value>();
        let listed = sessions
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["DeviceId"] == "test-device")
            .count();
        assert_eq!(listed, 1, "{sessions}");
    }

    #[tokio::test]
    async fn sign_in_on_one_device_leaves_other_devices_alone() {
        let (server, _guard, _a) = authenticated_server().await;
        let other = sign_in(&server, OTHER_DEVICE).await;
        sign_in(&server, AUTH_HEADER).await;
        assert_token_works(&server, &other).await;
    }

    #[tokio::test]
    async fn unified_resume_regression() {
        use crate::api::shows::test::{insert_series_with_episodes, insert_state};
        use chrono::{Duration, Utc};
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let mut user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let now = Utc::now().naive_utc();
        let (mut series, mut next) =
            insert_series_with_episodes(db, "Next", &["N1", "N2"]).await;
        let (_, mut rewatch) =
            insert_series_with_episodes(db, "Rewatch", &["R1", "R2"]).await;
        let (_, mut future) =
            insert_series_with_episodes(db, "Future", &["F1", "F2"]).await;
        for ep in next
            .iter_mut()
            .chain(rewatch.iter_mut())
            .chain(future.iter_mut())
        {
            ep.released_at = Some(now - Duration::days(30));
            ep.save(db)
                .await
                .unwrap();
        }
        // This future premiere must be excluded despite a past digital date.
        future[1].released_at = Some(now + Duration::days(10));
        future[1]
            .save(db)
            .await
            .unwrap();
        let mut movie = db::Media {
            id: Uuid::new_v4(),
            title: "Resume movie".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: Some(
                    db::NonEmptyString::try_new("tt1234567".to_string()).unwrap(),
                ),
                ..Default::default()
            },
            released_at: Some(now - Duration::days(30)),
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();
        for (id, count, position, date) in [
            (next[0].id, 1, 0, now),
            (rewatch[0].id, 1, 100, now - Duration::days(20)),
            (future[0].id, 1, 0, now),
            (movie.id, 0, 100, now - Duration::days(1)),
        ] {
            insert_state(db, user.id, id, count, position, Some(date), Some(date))
                .await;
        }

        // Default-off path already paginates in the database.
        let response = server
            .get("/users/me/items/resume?StartIndex=1&Limit=1")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await;
        response.assert_status_ok();
        let body: serde_json::Value = response.json();
        assert_eq!(
            body["Items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            body["Items"][0]["Id"],
            rewatch[0]
                .id
                .simple()
                .to_string()
        );

        let mut config = db::Settings::get_config_or_default(db).await;
        config.enable_next_up_in_continue_watching = Some(true);
        config.filter_by_digital_release_date = false;
        db::Settings::set_config(db, &config)
            .await
            .unwrap();

        // A genuinely untouched episode has no user_media_state row at all.
        let response = server.get("/users/me/items/resume?Limit=12&Recursive=true&Fields=PrimaryImageAspectRatio&ImageTypeLimit=1&EnableImageTypes=Primary%2CBackdrop%2CThumb&EnableTotalRecordCount=false&MediaTypes=Video")
            .add_header(http::header::AUTHORIZATION, auth.clone()).await;
        response.assert_status_ok();
        let body: serde_json::Value = response.json();
        assert_eq!(
            body["Items"][0]["Id"],
            next[1]
                .id
                .simple()
                .to_string()
        );
        assert_eq!(body["TotalRecordCount"], 0);

        insert_state(db, user.id, next[1].id, 0, 0, None, None).await;
        sqlx::query("UPDATE user_media_state SET favorite = 1 WHERE user_id = ? AND media_id = ?")
            .bind(user.id).bind(next[1].id).execute(db).await.unwrap();

        // Sorting, bounded-page dedup, scope, user data and actual premiere gating.
        for (query, expected) in [
            ("Limit=1".to_string(), vec![next[1].id]),
            ("StartIndex=1&Limit=1".to_string(), vec![movie.id]),
            (
                "Limit=10".to_string(),
                vec![next[1].id, movie.id, rewatch[0].id],
            ),
            (format!("SeriesId={}", series.id), vec![next[1].id]),
            (
                format!("ParentId={}&Recursive=true", series.id),
                vec![next[1].id],
            ),
            ("IsFavorite=true".to_string(), vec![next[1].id]),
            ("IncludeItemTypes=Movie".to_string(), vec![movie.id]),
        ] {
            let response = server
                .get(&format!("/users/me/items/resume?{query}"))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await;
            response.assert_status_ok();
            let body: serde_json::Value = response.json();
            let items = body["Items"]
                .as_array()
                .unwrap();
            let ids: Vec<&str> = items
                .iter()
                .map(|item| {
                    item["Id"]
                        .as_str()
                        .unwrap()
                })
                .collect();
            assert_eq!(
                ids,
                expected
                    .iter()
                    .map(|id| id
                        .simple()
                        .to_string())
                    .collect::<Vec<_>>(),
                "{query}"
            );
            if query == "Limit=1" {
                assert_eq!(body["TotalRecordCount"], 3);
            }
            for item in items {
                if item["Id"]
                    == next[1]
                        .id
                        .simple()
                        .to_string()
                {
                    assert_eq!(item["UserData"]["IsFavorite"], true);
                    assert_eq!(item["SeriesName"], "Next");
                }
            }
        }

        // Hide only the aggregate Next Up row.
        for (url, count) in [
            ("/shows/nextup".to_string(), 0),
            (format!("/shows/nextup?SeriesId={}", series.id), 1),
        ] {
            let response = server
                .get(&url)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await;
            response.assert_status_ok();
            assert_eq!(
                response.json::<serde_json::Value>()["Items"]
                    .as_array()
                    .unwrap()
                    .len(),
                count
            );
        }

        // A previously watched series can become hidden by an updated policy.
        series.certification_age = Some(18);
        series
            .save(db)
            .await
            .unwrap();
        let mut policy = user
            .policy
            .as_ref()
            .map(|p| {
                p.0.clone()
            })
            .unwrap_or_default();
        policy.max_parental_rating = Some(13);
        user.policy = Some(sqlx::types::Json(policy));
        user.save(db)
            .await
            .unwrap();
        let response = server
            .get(&format!("/users/me/items/resume?SeriesId={}", series.id))
            .add_header(http::header::AUTHORIZATION, auth)
            .await;
        response.assert_status_ok();
        assert!(
            response.json::<serde_json::Value>()["Items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn resume_defaults_limit_to_50_not_250() {
        let (server, guard, token) = authenticated_server().await;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let db = &guard
            .0
            .db;
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        for idx in 0..60 {
            let mut movie = db::Media {
                title: format!("Resume Movie {idx}"),
                kind: db::MediaKind::Movie,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(format!("tt7800{idx:03}")).ok(),
                    ..Default::default()
                },
                ..Default::default()
            };
            movie
                .save(db)
                .await
                .unwrap();
            let mut st = db::UserMediaState::get_or_new(db, &user, &movie)
                .await
                .unwrap();
            st.playback_position = 10_000_000;
            st.save(db)
                .await
                .unwrap();
        }

        let resp = server
            .get("/users/me/items/resume")
            .add_header(http::header::AUTHORIZATION, auth)
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["Items"]
                .as_array()
                .unwrap()
                .len(),
            50,
            "/users/me/items/resume must default to 50 items"
        );
        assert_eq!(body["TotalRecordCount"], 60);
    }

    #[tokio::test]
    async fn test_authenticate_valid_credentials() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "test", "Pw": "test" }))
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert!(
            body["AccessToken"]
                .as_str()
                .is_some_and(|t| !t.is_empty())
        );
        assert_eq!(body["User"]["Name"], "test");
    }

    #[tokio::test]
    async fn test_authenticate_wrong_password() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "test", "Pw": "wrongpassword" }))
            .expect_failure()
            .await;

        resp.assert_status_unauthorized();
    }

    #[tokio::test]
    async fn test_authenticate_unknown_user() {
        let (server, _ctx) = new_test_server()
            .await
            .unwrap();

        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "nobody", "Pw": "test" }))
            .expect_failure()
            .await;

        resp.assert_status_unauthorized();
    }

    async fn sign_in_as(
        server: &axum_test::TestServer,
        username: &str,
        pw: &str,
    ) -> serde_json::Value {
        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": username, "Pw": pw }))
            .await;
        resp.assert_status_ok();
        resp.json()
    }

    /// As in Jellyfin (`UserManager.GetUserByName`), the name matches
    /// whatever its case.
    #[tokio::test]
    async fn sign_in_ignores_the_case_of_the_name() {
        let (server, _guard) = new_test_server()
            .await
            .unwrap();
        for name in ["TEST", "Test"] {
            let body = sign_in_as(&server, name, "test").await;
            assert_eq!(body["User"]["Name"], "test");
        }
    }

    /// A sign-in that types the name in another case still logs out the
    /// device's earlier session.
    #[tokio::test]
    async fn sign_in_in_another_case_replaces_the_devices_earlier_token() {
        let (server, _guard, a) = authenticated_server().await;
        let body = sign_in_as(&server, "TEST", "test").await;
        let b = body["AccessToken"]
            .as_str()
            .unwrap();
        assert_token_rejected(&server, &a).await;
        assert_token_works(&server, b).await;
    }

    /// Users whose names differ only in case, made before names were matched
    /// without case, each keep signing in to their own account.
    #[tokio::test]
    async fn sign_in_prefers_the_exact_name() {
        let (server, guard) = new_test_server()
            .await
            .unwrap();
        let mut other =
            db::User::new_with_password(String::new(), "TEST".into(), "other", None)
                .unwrap();
        other
            .save(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();
        assert_eq!(
            sign_in_as(&server, "TEST", "other").await["User"]["Name"],
            "TEST"
        );
        assert_eq!(
            sign_in_as(&server, "test", "test").await["User"]["Name"],
            "test"
        );
    }

    /// As in Jellyfin (`UserManager.CreateUserAsync`).
    #[tokio::test]
    async fn creating_a_user_whose_name_differs_only_in_case_is_refused() {
        let (server, _guard, token) = authenticated_server().await;
        server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({ "Name": "TEST", "Password": "pw" }))
            .expect_failure()
            .await
            .assert_status_bad_request();
    }

    /// As in Jellyfin (`UserManager.RenameUser`): another user's name is
    /// refused in any case, and a user may change the case of their own.
    #[tokio::test]
    async fn renaming_to_another_users_name_in_another_case_is_refused() {
        let (server, _guard, token) = authenticated_server().await;
        let admin = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let mut other: serde_json::Value = server
            .post("/users/new")
            .add_header(http::header::AUTHORIZATION, admin.clone())
            .json(&json!({ "Name": "other", "Password": "pw" }))
            .await
            .json();
        let path = format!(
            "/users/{}",
            other["Id"]
                .as_str()
                .unwrap()
        );

        other["Name"] = json!("TEST");
        server
            .post(&path)
            .add_header(http::header::AUTHORIZATION, admin.clone())
            .json(&other)
            .expect_failure()
            .await
            .assert_status_bad_request();

        other["Name"] = json!("Other");
        server
            .post(&path)
            .add_header(http::header::AUTHORIZATION, admin)
            .json(&other)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(
            sign_in_as(&server, "other", "pw").await["User"]["Name"],
            "Other"
        );
    }

    #[tokio::test]
    async fn test_update_display_preferences() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // POST to save display preferences
        let resp = server
            .post("/displaypreferences/usersettings")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("userId", ""), ("client", "emby")])
            .json(&json!({
                "Id": "usersettings",
                "SortBy": "SortName",
                "RememberIndexing": false,
                "PrimaryImageHeight": 250,
                "PrimaryImageWidth": 250,
                "ScrollDirection": "Horizontal",
                "ShowBackdrop": true,
                "RememberSorting": false,
                "SortOrder": "Ascending",
                "ShowSidebar": false,
                "Client": "emby",
                "CustomPrefs": {
                    "chromecastVersion": "stable",
                    "skipForwardLength": "30000",
                    "skipBackLength": "10000",
                    "enableNextVideoInfoOverlay": "True",
                    "tvhome": "",
                    "dashboardTheme": ""
                }
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);

        // GET to verify the saved preferences are returned
        let resp = server
            .get("/displaypreferences/usersettings")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("userId", ""), ("client", "emby")])
            .await;

        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(body["SortBy"], "SortName");
        assert_eq!(body["ShowBackdrop"], true);
        assert_eq!(body["ScrollDirection"], "Horizontal");
        assert_eq!(body["SortOrder"], "Ascending");
        assert_eq!(body["CustomPrefs"]["chromecastVersion"], "stable");
    }

    /// `userId` names whose display preferences are read or written: an admin
    /// may name anyone, a regular user only themselves.
    #[tokio::test]
    async fn display_preferences_belong_to_the_named_user() {
        let (server, _guard, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);
        let admin = get_user_id(&server, &admin_auth).await;
        let (kid, kid_token) = regular_user(&server, &admin_auth, "kid").await;
        let kid_auth = auth_header_with_token(&kid_token);
        let prefs = |sort_by: &str| {
            json!({
                "Id": "usersettings",
                "SortBy": sort_by,
                "RememberIndexing": false,
                "PrimaryImageHeight": 250,
                "PrimaryImageWidth": 250,
                "ScrollDirection": "Horizontal",
                "ShowBackdrop": true,
                "RememberSorting": false,
                "SortOrder": "Ascending",
                "ShowSidebar": false,
                "Client": "emby",
                "CustomPrefs": {}
            })
        };

        server
            .post("/displaypreferences/usersettings")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .add_query_params(&[("userId", kid.as_str()), ("client", "emby")])
            .json(&prefs("DateCreated"))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let own = server
            .get("/displaypreferences/usersettings")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&kid_auth).unwrap(),
            )
            .add_query_params(&[("client", "emby")])
            .await;
        assert_eq!(own.json::<serde_json::Value>()["SortBy"], "DateCreated");

        let read = server
            .get("/displaypreferences/usersettings")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&kid_auth).unwrap(),
            )
            .add_query_params(&[("userId", admin.as_str()), ("client", "emby")])
            .expect_failure()
            .await;
        read.assert_status(StatusCode::FORBIDDEN);
        let write = server
            .post("/displaypreferences/usersettings")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&kid_auth).unwrap(),
            )
            .add_query_params(&[("userId", admin.as_str()), ("client", "emby")])
            .json(&prefs("Random"))
            .expect_failure()
            .await;
        write.assert_status(StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn display_preferences_are_kept_per_user() {
        let (server, _ctx, token) = authenticated_server().await;
        let admin = auth_header_with_token(&token);

        server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin).unwrap(),
            )
            .json(&json!({ "Name": "other", "Password": "pw" }))
            .await;
        let login = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "other", "Pw": "pw" }))
            .await;
        let other = auth_header_with_token(
            login.json::<serde_json::Value>()["AccessToken"]
                .as_str()
                .unwrap(),
        );

        // Both save the same id; the second save must not take the first one's row.
        for (auth, first) in [(&admin, "resume"), (&other, "smalllibrarytiles")] {
            server
                .post("/displaypreferences/usersettings")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(auth).unwrap(),
                )
                .add_query_params(&[("client", "emby")])
                .json(&json!({
                    "Id": "usersettings",
                    "RememberIndexing": false,
                    "PrimaryImageHeight": 250,
                    "PrimaryImageWidth": 250,
                    "ScrollDirection": "Horizontal",
                    "ShowBackdrop": true,
                    "RememberSorting": false,
                    "SortOrder": "Ascending",
                    "ShowSidebar": false,
                    "Client": "emby",
                    "CustomPrefs": { "homesection0": first }
                }))
                .await
                .assert_status(StatusCode::NO_CONTENT);
        }

        for (auth, first) in [(&admin, "resume"), (&other, "smalllibrarytiles")] {
            let body: serde_json::Value = server
                .get("/displaypreferences/usersettings")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(auth).unwrap(),
                )
                .add_query_params(&[("client", "emby")])
                .await
                .json();
            assert_eq!(body["CustomPrefs"]["homesection0"], first);
        }
    }

    /// A made-up name or default settings must never be saved as if sent.
    #[tokio::test]
    async fn an_edit_that_leaves_out_required_fields_changes_nothing() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let before = db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap();
        for body in [json!({}), json!({ "Name": "renamed" })] {
            let answer = server
                .post(&format!("/users/{}", before.id))
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .json(&body)
                .expect_failure()
                .await;
            assert_eq!(answer.status_code(), StatusCode::BAD_REQUEST, "{body}");
        }
        let after = db::User::get_by_id(db, &before.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.username, "test");
        assert_eq!(
            after
                .configuration
                .map(|c| c.0),
            before
                .configuration
                .map(|c| c.0)
        );
    }

    /// The policy as a client gets it, with `changes` made to it; `null` leaves
    /// a field out.
    async fn save_policy(
        server: &axum_test::TestServer,
        auth: &HeaderValue,
        user_id: Uuid,
        changes: serde_json::Value,
        status: StatusCode,
    ) {
        let user: serde_json::Value = server
            .get(&format!("/users/{user_id}"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .await
            .json();
        let mut policy = user["Policy"].clone();
        for (field, value) in changes
            .as_object()
            .unwrap()
        {
            if value.is_null() {
                policy
                    .as_object_mut()
                    .unwrap()
                    .remove(field);
            } else {
                policy[field] = value.clone();
            }
        }
        let request = server
            .post(&format!("/users/{user_id}/policy"))
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&policy);
        let answer = if status.is_success() {
            request.await
        } else {
            request
                .expect_failure()
                .await
        };
        assert_eq!(answer.status_code(), status, "{changes}");
    }

    #[tokio::test]
    async fn the_last_administrator_keeps_their_rights() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let admin = db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap()
            .id;
        let other: serde_json::Value = server
            .post("/users/new")
            .add_header(http::header::AUTHORIZATION, auth.clone())
            .json(&json!({ "Name": "other", "Password": "other" }))
            .await
            .json();
        let other = Uuid::parse_str(
            other["Id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let demote = json!({ "IsAdministrator": false });

        let promote = json!({ "IsAdministrator": true });
        let disable = json!({ "IsDisabled": true });
        let both = json!({ "IsAdministrator": true, "IsDisabled": true });

        for (user, changes, status) in [
            (admin, &demote, StatusCode::FORBIDDEN),
            (admin, &disable, StatusCode::FORBIDDEN),
            (other, &both, StatusCode::FORBIDDEN),
            // With a second administrator, one can go.
            (other, &promote, StatusCode::NO_CONTENT),
            (other, &disable, StatusCode::FORBIDDEN),
            (other, &demote, StatusCode::NO_CONTENT),
            (admin, &demote, StatusCode::FORBIDDEN),
            (other, &disable, StatusCode::NO_CONTENT),
        ] {
            save_policy(&server, &auth, user, changes.clone(), status).await;
        }
    }

    /// Jellyfin clients don't know Remux's own fields and leave them out.
    #[tokio::test]
    async fn saving_a_policy_elsewhere_keeps_the_filters() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let mut user = db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap();
        user.policy = Some(sqlx::types::Json(api::UserPolicy {
            is_administrator: true,
            filter_rules: Some(api::CollectionFilter {
                groups: vec![Default::default()],
                ..Default::default()
            }),
            stream_filter: Some(remux_sdks::remux::StreamFilter {
                rules: vec![remux_sdks::remux::StreamRule::Cached { value: true }],
                ..Default::default()
            }),
            enable_remote_search: false,
            ..Default::default()
        }));
        user.save(db)
            .await
            .unwrap();
        let stored = async || {
            db::User::get_by_id(db, &user.id)
                .await
                .unwrap()
                .unwrap()
                .policy
                .unwrap()
                .0
        };

        save_policy(
            &server,
            &auth,
            user.id,
            json!({
                "FilterRules": null,
                "StreamFilter": null,
                "EnableRemoteSearch": null,
                "EnableContentDownloading": false,
            }),
            StatusCode::NO_CONTENT,
        )
        .await;
        let policy = stored().await;
        assert!(!policy.enable_content_downloading, "the change is saved");
        assert!(
            policy
                .filter_rules
                .is_some()
        );
        assert!(
            policy
                .stream_filter
                .is_some()
        );
        assert!(!policy.enable_remote_search);

        // Only part of a policy is refused, as in Jellyfin.
        save_policy(
            &server,
            &auth,
            user.id,
            json!({ "AuthenticationProviderId": null }),
            StatusCode::BAD_REQUEST,
        )
        .await;

        // The dashboard clears them with empty ones.
        save_policy(
            &server,
            &auth,
            user.id,
            json!({
                "FilterRules": { "groups": [] },
                "StreamFilter": { "rules": [] },
                "EnableRemoteSearch": true,
            }),
            StatusCode::NO_CONTENT,
        )
        .await;
        let policy = stored().await;
        assert!(
            policy
                .filter_rules
                .is_none()
        );
        assert!(
            policy
                .stream_filter
                .is_none()
        );
        assert!(policy.enable_remote_search);
    }

    #[tokio::test]
    async fn test_update_user_configuration() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Get user ID from /users/me
        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let user: serde_json::Value = resp.json();
        let user_id = user["Id"]
            .as_str()
            .unwrap();

        // POST user configuration
        let resp = server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleLanguagePreference": "eng",
                "DisplayMissingEpisodes": false,
                "SubtitleMode": "Default",
                "EnableLocalPassword": false,
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "DisplayCollectionsView": false
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);

        // GET user again to verify configuration was persisted
        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        resp.assert_status_ok();
        let user: serde_json::Value = resp.json();
        assert_eq!(user["Configuration"]["SubtitleLanguagePreference"], "eng");
        assert_eq!(user["Configuration"]["EnableNextEpisodeAutoPlay"], true);
        assert_eq!(user["Configuration"]["HidePlayedInLatest"], true);
    }

    #[tokio::test]
    async fn test_update_user_configuration_jellyfin_sdk_route() {
        let (server, _ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let user: serde_json::Value = resp.json();
        let user_id = user["Id"]
            .as_str()
            .unwrap();

        // POST via the Jellyfin SDK-compatible route with userId query param
        let resp = server
            .post("/users/configuration")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("userId", user_id)])
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleLanguagePreference": "fre",
                "DisplayMissingEpisodes": false,
                "SubtitleMode": "Default",
                "EnableLocalPassword": false,
                "HidePlayedInLatest": false,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": false,
                "DisplayCollectionsView": true
            }))
            .await;

        resp.assert_status(StatusCode::NO_CONTENT);

        // Verify configuration was persisted
        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let user: serde_json::Value = resp.json();
        assert_eq!(user["Configuration"]["SubtitleLanguagePreference"], "fre");
        assert_eq!(user["Configuration"]["DisplayCollectionsView"], true);
    }

    /// Continue Watching must return items ordered most-recently-played first (issue #19).
    #[tokio::test]
    async fn test_resume_items_ordered_by_last_played_at() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        // Create two distinct media items.
        let older = insert_test_source(&ctx.0).await;
        let newer = insert_test_source(&ctx.0).await;

        // Resolve the test user.
        let user = db::User::get_by_username(
            &ctx.0
                .db,
            "test",
        )
        .await
        .unwrap()
        .unwrap();

        // Insert user_media_state rows with explicit last_played_at so the
        // ordering is deterministic regardless of wall-clock speed.
        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, playback_position, last_played_at) \
             VALUES (?1, ?2, 60, '2026-01-01T10:00:00Z'), (?1, ?3, 60, '2026-01-01T11:00:00Z')",
        )
        .bind(user.id)
        .bind(older.id)
        .bind(newer.id)
        .execute(&ctx.0.db)
        .await
        .unwrap();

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
        assert_eq!(items.len(), 2, "both in-progress items must appear");
        // newer (11:00) must be first, older (10:00) second
        assert_eq!(
            items[0]["Id"]
                .as_str()
                .unwrap(),
            newer
                .id
                .simple()
                .to_string(),
            "most-recently-played item must be first"
        );
        assert_eq!(
            items[1]["Id"]
                .as_str()
                .unwrap(),
            older
                .id
                .simple()
                .to_string(),
            "least-recently-played item must be second"
        );
    }

    /// Continue Watching must exclude items currently playing in an active
    /// session for the requesting user when `ExcludeActiveSessions=true` (refs #952).
    #[tokio::test]
    async fn resume_excludes_active_sessions() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &ctx
            .0
            .db;

        let movie_a = insert_test_source(&ctx.0).await;
        let movie_b = insert_test_source(&ctx.0).await;

        let user = db::User::get_by_username(db, "test")
            .await
            .unwrap()
            .unwrap();

        sqlx::query(
            "INSERT INTO user_media_state (user_id, media_id, playback_position, last_played_at) VALUES \
             (?1, ?2, 60, '2026-01-01 10:00:00'), \
             (?1, ?3, 60, '2026-01-01 11:00:00')",
        )
        .bind(user.id)
        .bind(movie_a.id)
        .bind(movie_b.id)
        .execute(db)
        .await
        .unwrap();

        // Active reported playback session for the requesting user on movie_a.
        let play_resp = server
            .post("/sessions/playing")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&serde_json::json!({
                "ItemId": movie_a.id.simple().to_string(),
                "PlaySessionId": "active-session-a",
                "PositionTicks": 600_000_000i64,
            }))
            .await;
        play_resp.assert_status_no_content();

        // Active reported playback session for a *different* user on movie_b.
        let other_user_id = uuid::Uuid::new_v4();
        let mut other_session =
            crate::playback_session::PlaybackSession::playing_for_test(
                "active-session-other",
                movie_b.id,
                None,
            );
        other_session.user_id = other_user_id;
        ctx.0
            .sessions
            .insert(other_session)
            .await;

        // Omitted or false: both movies appear.
        for path in [
            "/useritems/resume",
            "/useritems/resume?ExcludeActiveSessions=false",
        ] {
            let resp = server
                .get(path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .await;
            resp.assert_status_ok();
            let body: serde_json::Value = resp.json();
            assert_eq!(body["TotalRecordCount"], 2, "path={path}");
        }

        // ExcludeActiveSessions=true: movie_a is excluded, movie_b remains.
        let resp = server
            .get("/useritems/resume?ExcludeActiveSessions=true")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(body["TotalRecordCount"], 1);
        let ids: Vec<&str> = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["Id"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                movie_b
                    .id
                    .simple()
                    .to_string()
            ]
        );

        // Unified feed (enable_next_up_in_continue_watching=true) also honors
        // ExcludeActiveSessions=true with exact TotalRecordCount.
        let mut cfg = db::Settings::get_config_or_default(db).await;
        cfg.enable_next_up_in_continue_watching = Some(true);
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let unified = server
            .get("/useritems/resume?ExcludeActiveSessions=true")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        unified.assert_status_ok();
        let unified_body: serde_json::Value = unified.json();
        assert_eq!(unified_body["TotalRecordCount"], 1);
        let unified_ids: Vec<&str> = unified_body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["Id"].as_str())
            .collect();
        assert_eq!(
            unified_ids,
            vec![
                movie_b
                    .id
                    .simple()
                    .to_string()
            ]
        );
    }

    /// A previously fully-watched item (play_count > 0) that is being re-watched
    /// mid-stream must appear in Continue Watching.
    #[tokio::test]
    async fn resume_includes_rewatched_items() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let media = insert_test_source(&ctx.0).await;

        let user = db::User::get_by_username(
            &ctx.0
                .db,
            "test",
        )
        .await
        .unwrap()
        .unwrap();

        // Simulate a re-watch: play_count=1 (fully watched before),
        // playback_position=120 (stopped mid-stream this time).
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, play_count, playback_position, last_played_at) \
             VALUES (?, ?, 1, 120, '2026-01-01T12:00:00Z')",
        )
        .bind(user.id)
        .bind(media.id)
        .execute(
            &ctx.0
                .db,
        )
        .await
        .unwrap();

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
            "re-watched item with playback_position > 0 must appear in Continue Watching"
        );
        assert_eq!(
            items[0]["Id"]
                .as_str()
                .unwrap(),
            media
                .id
                .simple()
                .to_string(),
        );
    }

    /// Marking a season as played must not mark unreleased episodes when the
    /// release-date filter is enabled.
    #[tokio::test]
    async fn mark_season_played_skips_unreleased_episodes() {
        use chrono::Utc;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let future = now + chrono::Duration::days(30);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_msp_001".to_string()).ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "TestSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_msp_001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let season_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        let make_ep = |n: u32, released_at: Option<chrono::NaiveDateTime>| db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:{n}", season_id),
            ),
            title: format!("Ep{n}"),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(n as i64),
            digital_released_at: released_at,
            ..Default::default()
        };

        let mut ep1 = make_ep(1, Some(now - chrono::Duration::days(7)));
        ep1.save(db)
            .await
            .unwrap();
        let mut ep2 = make_ep(2, Some(future));
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Mark the season as played via the API.
        server
            .post(&format!("/users/{}/playeditems/{}", user.id, season.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        // ep1 (released) must be marked played.
        let ep1_state: Option<db::UserMediaState> = sqlx::query_as(
            "SELECT * FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user.id)
        .bind(ep1.id)
        .fetch_optional(db)
        .await
        .unwrap();
        assert!(
            ep1_state
                .map(|s| s.play_count > 0)
                .unwrap_or(false),
            "released episode must be marked played"
        );

        // ep2 (unreleased) must NOT be marked played.
        let ep2_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(ep2.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(ep2_count, 0, "unreleased episode must not be marked played");
    }

    /// When all released episodes in a season are individually marked played,
    /// the season itself should cascade to played — even if an unreleased episode
    /// exists (it is excluded from the "unplayed count" check).
    #[tokio::test]
    async fn mark_episode_played_cascades_season_when_all_released_watched() {
        use chrono::Utc;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let future = now + chrono::Duration::days(30);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_mec_001".to_string()).ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "CascadeSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_mec_001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let season_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        let make_ep = |n: u32, released_at: Option<chrono::NaiveDateTime>| db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:{n}", season_id),
            ),
            title: format!("Ep{n}"),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(n as i64),
            digital_released_at: released_at,
            ..Default::default()
        };

        let mut ep1 = make_ep(1, Some(now - chrono::Duration::days(7)));
        ep1.save(db)
            .await
            .unwrap();
        let mut ep2 = make_ep(2, Some(future));
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Mark only ep1 (the single released episode) as played.
        server
            .post(&format!("/users/{}/playeditems/{}", user.id, ep1.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        // The season should cascade to played because all released episodes are watched.
        let season_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(season.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(
            season_count, 1,
            "season should be marked played when all released episodes are watched"
        );

        // ep2 (unreleased) must still be unplayed.
        let ep2_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(ep2.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(ep2_count, 0, "unreleased episode must remain unplayed");
    }

    /// Marking a whole series as played must not mark seasons that have no released
    /// episodes (e.g. a future season). Verified bug: `child_season_ids` had no threshold filter.
    #[tokio::test]
    async fn mark_series_played_skips_unreleased_seasons() {
        use chrono::Utc;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let future = now + chrono::Duration::days(30);
        let past = now - chrono::Duration::days(7);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_mss_001".to_string()).ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "SkipUnreleasedSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_mss_001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let s1_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        // Season 1 — has a released episode
        let mut s1 = db::Media {
            id: s1_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        s1.save(db)
            .await
            .unwrap();

        let mut ep1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", s1_id),
            ),
            title: "S1E1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(s1.id),
            parent_idx: Some(1),
            idx: Some(1),
            digital_released_at: Some(past),
            ..Default::default()
        };
        ep1.save(db)
            .await
            .unwrap();

        let s2_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:2", series.id),
        );
        // Season 2 — only has an unreleased episode
        let mut s2 = db::Media {
            id: s2_id,
            title: "Season 2".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(2),
            ..Default::default()
        };
        s2.save(db)
            .await
            .unwrap();

        let mut ep2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", s2_id),
            ),
            title: "S2E1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(s2.id),
            parent_idx: Some(2),
            idx: Some(1),
            digital_released_at: Some(future),
            ..Default::default()
        };
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        server
            .post(&format!("/users/{}/playeditems/{}", user.id, series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        // Season 1 must be marked played.
        let s1_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(s1.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert!(s1_count > 0, "released season must be marked played");

        // Season 2 must NOT be marked played.
        let s2_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(s2.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(s2_count, 0, "unreleased season must not be marked played");

        // ep2 (unreleased) must NOT be marked played.
        let ep2_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(ep2.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(ep2_count, 0, "unreleased episode must not be marked played");
    }

    /// After marking a whole series played, the series itself should show
    /// `unplayed_item_count = 0` when the release-date filter is active (unreleased
    /// episodes must not count toward the badge). Verified bug: the count query had
    /// no threshold filter.
    #[tokio::test]
    async fn mark_series_played_series_shows_as_watched() {
        use chrono::Utc;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let future = now + chrono::Duration::days(30);
        let past = now - chrono::Duration::days(7);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_msw_001".to_string()).ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "SeriesWatchedTest".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_msw_001".to_string()).ok(),
                ..Default::default()
            },
            digital_released_at: Some(past),
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let s1_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        let mut s1 = db::Media {
            id: s1_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        s1.save(db)
            .await
            .unwrap();

        let mut ep1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", s1_id),
            ),
            title: "S1E1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(s1.id),
            parent_idx: Some(1),
            idx: Some(1),
            digital_released_at: Some(past),
            ..Default::default()
        };
        ep1.save(db)
            .await
            .unwrap();

        // Unreleased episode in the same season
        let mut ep2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:2", s1_id),
            ),
            title: "S1E2".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(s1.id),
            parent_idx: Some(1),
            idx: Some(2),
            digital_released_at: Some(future),
            ..Default::default()
        };
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        server
            .post(&format!("/users/{}/playeditems/{}", user.id, series.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        // Fetch the series via get_by_filter with user state and release threshold.
        let threshold = cfg
            .release_date_threshold()
            .unwrap();
        let results = db::Media::get_by_filter(
            db,
            &db::MediaFilter {
                id: Some(vec![series.id]),
                include_user_state: true,
                user_id: Some(user.id),
                digital_released_before: Some(threshold),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let series_record = results
            .records
            .into_iter()
            .find(|m| m.id == series.id)
            .expect("series must be in result");

        assert_eq!(
            series_record.unplayed_item_count,
            Some(0),
            "unplayed_item_count must be 0 when unreleased episodes are excluded by threshold"
        );

        let played_at = series_record
            .user_state
            .as_ref()
            .and_then(|s| s.played_at);
        assert!(played_at.is_some(), "series must have played_at set");
    }

    /// Marking a season played should cascade to the series when all RELEASED seasons
    /// are watched — even if an unreleased season exists.
    /// Bug: `cascade_played_to_series` used `count_unplayed_children` with no threshold,
    /// so the unreleased season was counted as unplayed and cascade was suppressed.
    #[tokio::test]
    async fn mark_season_played_cascades_series_when_all_released_seasons_watched() {
        use chrono::Utc;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let future = now + chrono::Duration::days(30);
        let past = now - chrono::Duration::days(7);

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_msc_001".to_string()).ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "CascadeSeriesTest".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_msc_001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let s1_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        // Season 1 — has a released episode
        let mut s1 = db::Media {
            id: s1_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        s1.save(db)
            .await
            .unwrap();

        let mut ep1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", s1_id),
            ),
            title: "S1E1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(s1.id),
            parent_idx: Some(1),
            idx: Some(1),
            digital_released_at: Some(past),
            ..Default::default()
        };
        ep1.save(db)
            .await
            .unwrap();

        let s2_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:2", series.id),
        );
        // Season 2 — only has an unreleased episode (upcoming season)
        let mut s2 = db::Media {
            id: s2_id,
            title: "Season 2".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(2),
            ..Default::default()
        };
        s2.save(db)
            .await
            .unwrap();

        let mut ep2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", s2_id),
            ),
            title: "S2E1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(s2.id),
            parent_idx: Some(2),
            idx: Some(1),
            digital_released_at: Some(future),
            ..Default::default()
        };
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Mark only Season 1 as played (not the series directly).
        server
            .post(&format!("/users/{}/playeditems/{}", user.id, s1.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        // The series must cascade to played because all released seasons are watched.
        let series_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(series.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert!(
            series_count > 0,
            "series must cascade to played when all released seasons are watched"
        );

        // Season 2 (unreleased) must remain unplayed.
        let s2_count: i64 =
            sqlx::query_scalar("SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?")
                .bind(user.id)
                .bind(s2.id)
                .fetch_optional(db)
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(s2_count, 0, "unreleased season must remain unplayed");
    }

    /// When a season is marked played with the filter active, an episode whose
    /// `digital_released_at` AND `released_at` are both NULL (anime, no TVDB air date)
    /// must NOT be marked played. Currently fails because the NULL date falls back to
    /// `'1900-01-01'` in `push_release_date_filter`, treating the episode as released.
    #[tokio::test]
    async fn null_air_date_episode_not_marked_played_when_season_marked() {
        use chrono::Utc;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();

        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_null_s_001".to_string()).ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "NullDateSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_null_s_001".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let season_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        let series_id = series.id;
        let make_ep =
            |n: u32, digital_released_at: Option<chrono::NaiveDateTime>| db::Media {
                id: crate::common::stable_media_uuid(
                    &db::MediaKind::Episode,
                    &format!("{}:{n}", season_id),
                ),
                title: format!("Ep{n}"),
                kind: db::MediaKind::Episode,
                grandparent_id: Some(series_id),
                parent_id: Some(season_id),
                parent_idx: Some(1),
                idx: Some(n as i64),
                digital_released_at,
                ..Default::default()
            };

        // ep1: released (past date)
        let mut ep1 = make_ep(1, Some(now - chrono::Duration::days(7)));
        ep1.save(db)
            .await
            .unwrap();

        // ep2: no air date at all — anime series where TVDB has no release date
        let mut ep2 = make_ep(2, None);
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        server
            .post(&format!("/users/{}/playeditems/{}", user.id, season.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        let ep1_count: i64 = sqlx::query_scalar(
            "SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user.id)
        .bind(ep1.id)
        .fetch_optional(db)
        .await
        .unwrap()
        .unwrap_or(0);
        assert!(ep1_count > 0, "released episode must be marked played");

        // ep2 has no air date — must be treated as unreleased and stay unplayed.
        let ep2_count: i64 = sqlx::query_scalar(
            "SELECT COALESCE(play_count, 0) FROM user_media_state WHERE user_id = ? AND media_id = ?",
        )
        .bind(user.id)
        .bind(ep2.id)
        .fetch_optional(db)
        .await
        .unwrap()
        .unwrap_or(0);
        assert_eq!(
            ep2_count, 0,
            "null-date episode (no TVDB air date) must not be marked played"
        );
    }

    /// With the release-date filter active, an episode with no air date (NULL
    /// `digital_released_at` and `released_at`) must not contribute to the series'
    /// `unplayed_item_count`. Currently fails because the NULL date collapses to
    /// `'1900-01-01'`, passing the threshold and being counted as unplayed.
    #[tokio::test]
    async fn null_air_date_episode_excluded_from_unplayed_count() {
        use chrono::Utc;

        let (server, guard, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);
        let db = &guard
            .0
            .db;

        let cfg = api::ServerConfiguration {
            filter_by_digital_release_date: true,
            digital_release_buffer_days: 0,
            ..Default::default()
        };
        db::Settings::set_config(db, &cfg)
            .await
            .unwrap();

        let now = Utc::now().naive_utc();
        let mut series = db::Media {
            id: uuid::Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new("tt_null_uc_001".to_string())
                        .ok(),
                    ..Default::default()
                },
                season: None,
                episode: None,
            }),
            title: "NullDateCountSeries".to_string(),
            kind: db::MediaKind::Series,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt_null_uc_001".to_string()).ok(),
                ..Default::default()
            },
            digital_released_at: Some(now - chrono::Duration::days(365)),
            ..Default::default()
        };
        series
            .save(db)
            .await
            .unwrap();

        let season_id = crate::common::stable_media_uuid(
            &db::MediaKind::Season,
            &format!("{}:1", series.id),
        );
        let mut season = db::Media {
            id: season_id,
            title: "Season 1".to_string(),
            kind: db::MediaKind::Season,
            grandparent_id: Some(series.id),
            parent_id: Some(series.id),
            idx: Some(1),
            ..Default::default()
        };
        season
            .save(db)
            .await
            .unwrap();

        // ep1: released (past date)
        let mut ep1 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:1", season_id),
            ),
            title: "S1E1".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(1),
            digital_released_at: Some(now - chrono::Duration::days(7)),
            ..Default::default()
        };
        ep1.save(db)
            .await
            .unwrap();

        // ep2: no air date at all — anime, TVDB has no release date
        let mut ep2 = db::Media {
            id: crate::common::stable_media_uuid(
                &db::MediaKind::Episode,
                &format!("{}:2", season_id),
            ),
            title: "S1E2".to_string(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            parent_id: Some(season.id),
            parent_idx: Some(1),
            idx: Some(2),
            digital_released_at: None,
            released_at: None,
            ..Default::default()
        };
        ep2.save(db)
            .await
            .unwrap();

        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();

        // Mark ep1 (the only released episode) as played via the API.
        server
            .post(&format!("/users/{}/playeditems/{}", user.id, ep1.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;

        // Fetch the series with the filter active — unplayed_item_count must be 0.
        let threshold = cfg
            .release_date_threshold()
            .unwrap();
        let results = db::Media::get_by_filter(
            db,
            &db::MediaFilter {
                id: Some(vec![series.id]),
                include_user_state: true,
                user_id: Some(user.id),
                digital_released_before: Some(threshold),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let series_record = results
            .records
            .into_iter()
            .find(|m| m.id == series.id)
            .expect("series must be in result");

        assert_eq!(
            series_record.unplayed_item_count,
            Some(0),
            "null-date episode must not be counted as unplayed when the release-date filter is active"
        );
    }

    // Regression: POST /Users/{userId}/Configuration was ignoring the path user_id and always
    // writing to the session user's own config. An admin updating another user's subtitle
    // preferences would silently overwrite their own instead.
    #[tokio::test]
    async fn user_configuration_admin_updates_other_user() {
        let (server, _ctx, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);

        // Create a second non-admin user.
        let resp = server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .json(&json!({ "Name": "subtitleuser", "Password": "pass1234" }))
            .await;
        resp.assert_status_ok();
        let other: serde_json::Value = resp.json();
        let other_id = other["Id"]
            .as_str()
            .unwrap();

        // Admin updates the other user's subtitle preferences.
        let resp = server
            .post(&format!("/users/{}/configuration", other_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleLanguagePreference": "fra",
                "SubtitleMode": "Always",
                "DisplayMissingEpisodes": false,
                "EnableLocalPassword": false,
                "HidePlayedInLatest": false,
                "RememberAudioSelections": false,
                "RememberSubtitleSelections": false,
                "EnableNextEpisodeAutoPlay": false,
                "DisplayCollectionsView": false
            }))
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);

        // Authenticate as the other user and verify their config was updated.
        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "subtitleuser", "Pw": "pass1234" }))
            .await;
        resp.assert_status_ok();
        let other_token = resp.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let other_auth = auth_header_with_token(&other_token);

        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&other_auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["Configuration"]["SubtitleLanguagePreference"], "fra",
            "admin update must write to target user, not to the admin's own config"
        );
        assert_eq!(body["Configuration"]["SubtitleMode"], "Always");
    }

    /// GHSA-9p6g: display preferences named by `user_id` are only read or
    /// changed by that user or an admin.
    #[tokio::test]
    async fn only_the_user_or_an_admin_uses_display_preferences() {
        let (server, _ctx, token) = authenticated_server().await;
        let header = |token: &str| {
            HeaderValue::from_str(&auth_header_with_token(token)).unwrap()
        };
        let mut ids = vec![];
        let mut tokens = vec![];
        for name in ["alice", "bob"] {
            let created = server
                .post("/users/new")
                .add_header(http::header::AUTHORIZATION, header(&token))
                .json(&json!({ "Name": name, "Password": "pw" }))
                .await;
            ids.push(
                created.json::<serde_json::Value>()["Id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
            let login = server
                .post("/users/authenticatebyname")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_static(AUTH_HEADER),
                )
                .json(&json!({ "Username": name, "Pw": "pw" }))
                .await;
            tokens.push(
                login.json::<serde_json::Value>()["AccessToken"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let (alice, bob, bob_id) = (&tokens[0], &tokens[1], &ids[1]);
        let own = "/displaypreferences/usersettings?client=emby";
        let bobs = format!("{own}&user_id={bob_id}");

        // Bob saves his own preferences.
        let mut prefs = server
            .get(own)
            .add_header(http::header::AUTHORIZATION, header(bob))
            .await
            .json::<serde_json::Value>();
        prefs["SortBy"] = json!("PremiereDate");
        server
            .post(own)
            .add_header(http::header::AUTHORIZATION, header(bob))
            .json(&prefs)
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        // Alice can neither read nor overwrite them: 403, as Jellyfin answers a
        // non-admin naming another user.
        server
            .get(&bobs)
            .add_header(http::header::AUTHORIZATION, header(alice))
            .expect_failure()
            .await
            .assert_status(http::StatusCode::FORBIDDEN);
        prefs["SortBy"] = json!("DateCreated");
        server
            .post(&bobs)
            .add_header(http::header::AUTHORIZATION, header(alice))
            .json(&prefs)
            .expect_failure()
            .await
            .assert_status(http::StatusCode::FORBIDDEN);
        let after = server
            .get(own)
            .add_header(http::header::AUTHORIZATION, header(bob))
            .await
            .json::<serde_json::Value>();
        assert_eq!(after["SortBy"], "PremiereDate");

        // An admin still can.
        server
            .get(&bobs)
            .add_header(http::header::AUTHORIZATION, header(&token))
            .await
            .assert_status_ok();
    }

    #[tokio::test]
    async fn user_configuration_non_admin_cannot_update_other_user() {
        let (server, _ctx, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);

        // Get admin user ID.
        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let admin_id = resp.json::<serde_json::Value>()["Id"]
            .as_str()
            .unwrap()
            .to_string();

        // Create a non-admin user.
        let resp = server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .json(&json!({ "Name": "regularuser", "Password": "pass1234" }))
            .await;
        resp.assert_status_ok();

        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "regularuser", "Pw": "pass1234" }))
            .await;
        resp.assert_status_ok();
        let regular_token = resp.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let regular_auth = auth_header_with_token(&regular_token);

        // Non-admin tries to update the admin's configuration — should be rejected.
        let resp = server
            .post(&format!("/users/{}/configuration", admin_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&regular_auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleLanguagePreference": "deu",
                "SubtitleMode": "Default",
                "DisplayMissingEpisodes": false,
                "EnableLocalPassword": false,
                "HidePlayedInLatest": false,
                "RememberAudioSelections": false,
                "RememberSubtitleSelections": false,
                "EnableNextEpisodeAutoPlay": false,
                "DisplayCollectionsView": false
            }))
            .expect_failure()
            .await;
        resp.assert_status_unauthorized();
    }

    #[tokio::test]
    async fn user_configuration_user_updates_own() {
        let (server, _ctx, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);

        // Create a non-admin user.
        let resp = server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .json(&json!({ "Name": "selfupdateuser", "Password": "pass1234" }))
            .await;
        resp.assert_status_ok();
        let created: serde_json::Value = resp.json();
        let self_id = created["Id"]
            .as_str()
            .unwrap();

        // Authenticate as the non-admin user.
        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "selfupdateuser", "Pw": "pass1234" }))
            .await;
        resp.assert_status_ok();
        let self_token = resp.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let self_auth = auth_header_with_token(&self_token);

        // Non-admin user updates their own configuration via the canonical route.
        let resp = server
            .post(&format!("/users/{}/configuration", self_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&self_auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleLanguagePreference": "jpn",
                "SubtitleMode": "Always",
                "DisplayMissingEpisodes": true,
                "EnableLocalPassword": false,
                "HidePlayedInLatest": false,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "DisplayCollectionsView": false
            }))
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);

        // Verify the change was applied to the right user.
        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&self_auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let body: serde_json::Value = resp.json();
        assert_eq!(body["Configuration"]["SubtitleLanguagePreference"], "jpn");
        assert_eq!(body["Configuration"]["SubtitleMode"], "Always");
        assert_eq!(body["Configuration"]["DisplayMissingEpisodes"], true);
    }

    #[tokio::test]
    async fn rating_endpoint_stores_jellyfin_like_values_and_derives_likes() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        // Jellyfin's /Rating endpoint is a shorthand over the 0-10 Rating: a
        // like stores 10, a dislike stores 1, and Likes is derived at 6.5.
        let resp = server
            .post(&format!("/useritems/{}/rating?likes=true", item.id))
            .add_header(auth().0, auth().1)
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(body["Rating"], 10.0);
        assert_eq!(body["Likes"], true);

        let resp = server
            .post(&format!("/useritems/{}/rating?likes=false", item.id))
            .add_header(auth().0, auth().1)
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(body["Rating"], 1.0);
        assert_eq!(body["Likes"], false);
    }

    #[tokio::test]
    async fn deleting_a_rating_clears_both_rating_and_likes() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        server
            .post(&format!("/useritems/{}/rating?likes=true", item.id))
            .add_header(auth().0, auth().1)
            .await;
        let resp = server
            .delete(&format!("/useritems/{}/rating", item.id))
            .add_header(auth().0, auth().1)
            .await;
        let body: serde_json::Value = resp.json();
        assert!(body["Rating"].is_null());
        assert!(body["Likes"].is_null());
    }

    #[tokio::test]
    async fn a_rating_survives_a_reload() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        server
            .post(&format!("/useritems/{}/rating?likes=true", item.id))
            .add_header(auth().0, auth().1)
            .await;

        // Read it back through the item endpoint rather than the write's
        // response, so a column that never persisted would be caught.
        let resp = server
            .get(&format!("/items/{}", item.id))
            .add_header(auth().0, auth().1)
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(body["UserData"]["Rating"], 10.0);
        assert_eq!(body["UserData"]["Likes"], true);
    }

    #[tokio::test]
    async fn a_user_cannot_rate_another_users_item() {
        let (server, _ctx, token) = authenticated_server().await;
        let other = Uuid::new_v4();
        let resp = server
            .post(&format!(
                "/users/{}/items/{}/rating?likes=true",
                other,
                Uuid::new_v4()
            ))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .expect_failure()
            .await;
        assert_ne!(resp.status_code(), http::StatusCode::OK);
    }

    #[tokio::test]
    async fn an_explicit_rating_is_stored_and_beats_likes() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        let resp = server
            .post(&format!("/useritems/{}/rating?rating=7", item.id))
            .add_header(auth().0, auth().1)
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(body["Rating"], 7.0);
        // 7 is above the 6.5 threshold, so it reads as liked.
        assert_eq!(body["Likes"], true);

        // When both are given, rating wins.
        let resp = server
            .post(&format!(
                "/useritems/{}/rating?likes=true&rating=3",
                item.id
            ))
            .add_header(auth().0, auth().1)
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(body["Rating"], 3.0);
        assert_eq!(body["Likes"], false);
    }

    /// Range and threshold boundaries are pinned as unit tests on
    /// [`db::UserRating`]; this covers the endpoint rejecting rather than storing.
    #[tokio::test]
    async fn ratings_outside_the_range_are_rejected_with_400() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;

        for bad in [
            "-0.000000000000001",
            "-1",
            "10.000000000000002",
            "11",
            "NaN",
            "inf",
            "-inf",
            "abc",
        ] {
            let resp = server
                .post(&format!("/useritems/{}/rating?rating={bad}", item.id))
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
                )
                .expect_failure()
                .await;
            assert_eq!(
                resp.status_code(),
                http::StatusCode::BAD_REQUEST,
                "rating={bad} should be rejected"
            );
        }

        // A rejected write must not have stored anything.
        let resp = server
            .get(&format!("/items/{}", item.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .await;
        let body: serde_json::Value = resp.json();
        assert!(body["UserData"]["Rating"].is_null());
    }

    #[tokio::test]
    async fn the_boundary_rating_values_are_accepted() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        for (value, expect_liked) in [
            ("0", false),
            ("6.499999999999999", false),
            ("6.5", true),
            ("10", true),
        ] {
            let resp = server
                .post(&format!("/useritems/{}/rating?rating={value}", item.id))
                .add_header(auth().0, auth().1)
                .await;
            let body: serde_json::Value = resp.json();
            assert_eq!(
                body["Rating"]
                    .as_f64()
                    .unwrap(),
                value
                    .parse::<f64>()
                    .unwrap(),
                "rating={value} was not stored as sent"
            );
            assert_eq!(
                body["Likes"], expect_liked,
                "rating={value} derived the wrong Likes"
            );
        }
    }

    /// Regression test for a Jellyfin-compatible sync client (e.g. CrossWatch)
    /// restoring watched state: it sends `Played` and `PlaybackPositionTicks`
    /// in the same request, and the position must not be clobbered as a side
    /// effect of applying `Played`.
    #[tokio::test]
    async fn userdata_endpoint_applies_played_and_position_together() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        let resp = server
            .post(&format!("/useritems/{}/userdata", item.id))
            .add_header(auth().0, auth().1)
            .json(&json!({
                "Played": true,
                "PlaybackPositionTicks": 120_000_000,
                "LastPlayedDate": "2026-09-16T18:00:00Z",
            }))
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(body["Played"], true);
        assert_eq!(body["PlaybackPositionTicks"], 120_000_000);
        assert_eq!(body["LastPlayedDate"], "2026-09-16T18:00:00Z");

        // Regression check: `UserMediaState::save` used to hardcode `now()`
        // for `last_played_at` regardless of the field actually set on the
        // struct, so the supplied date only ever appeared in this immediate
        // response (built from the in-memory value) and was silently
        // replaced by the time of the very next read.
        let resp = server
            .get(&format!("/items/{}", item.id))
            .add_header(auth().0, auth().1)
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(
            body["UserData"]["LastPlayedDate"], "2026-09-16T18:00:00Z",
            "the supplied LastPlayedDate must survive a fresh read from the database"
        );
    }

    /// A save that only sets the resume position (a client's "remove from
    /// Continue Watching") still tells the user's other clients, as Jellyfin
    /// does for every user-data save but playback progress.
    #[tokio::test]
    async fn userdata_endpoint_position_only_save_notifies_clients() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let mut events = ctx
            .0
            .ws_tx
            .subscribe();

        server
            .post(&format!("/useritems/{}/userdata", item.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({ "PlaybackPositionTicks": 0 }))
            .await;

        let event =
            tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .expect("no event within 5 s")
                .unwrap();
        assert!(
            matches!(
                event,
                crate::ws::WsEvent::UserDataChanged { item_id, .. } if item_id == item.id
            ),
            "{event:?}"
        );
    }

    /// `Played: false` must clear the derived `played` state (both
    /// `play_count` and `played_at` in the underlying row — see
    /// `UserMediaState::apply_update`) without touching fields the request
    /// didn't mention.
    #[tokio::test]
    async fn userdata_endpoint_unplaying_does_not_touch_unrelated_fields() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        server
            .post(&format!("/useritems/{}/userdata", item.id))
            .add_header(auth().0, auth().1)
            .json(&json!({
                "Played": true,
                "PlaybackPositionTicks": 120_000_000,
                "IsFavorite": true,
            }))
            .await;

        let resp = server
            .post(&format!("/useritems/{}/userdata", item.id))
            .add_header(auth().0, auth().1)
            .json(&json!({ "Played": false }))
            .await;
        let body: serde_json::Value = resp.json();
        assert_eq!(body["Played"], false);
        assert_eq!(
            body["PlaybackPositionTicks"], 120_000_000,
            "position must survive an unrelated Played update"
        );
        assert_eq!(
            body["IsFavorite"], true,
            "favorite must survive an unrelated Played update"
        );
    }

    #[tokio::test]
    async fn userdata_endpoint_rejects_an_out_of_range_rating() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;

        let resp = server
            .post(&format!("/useritems/{}/userdata", item.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({ "Rating": 11 }))
            .expect_failure()
            .await;
        assert_eq!(resp.status_code(), http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn userdata_endpoint_rejects_negative_position_and_play_count() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        let resp = server
            .post(&format!("/useritems/{}/userdata", item.id))
            .add_header(auth().0, auth().1)
            .json(&json!({ "PlaybackPositionTicks": -1 }))
            .expect_failure()
            .await;
        assert_eq!(resp.status_code(), http::StatusCode::BAD_REQUEST);

        let resp = server
            .post(&format!("/useritems/{}/userdata", item.id))
            .add_header(auth().0, auth().1)
            .json(&json!({ "PlayCount": -1 }))
            .expect_failure()
            .await;
        assert_eq!(resp.status_code(), http::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn favoriting_for_another_user_does_not_silently_hit_your_own() {
        // The path user_id used to be ignored: an admin favouriting on behalf
        // of someone else marked it for themselves instead, and the target was
        // left untouched. Nothing failed, so it went unnoticed.
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        let other = server
            .post("/users/new")
            .add_header(auth().0, auth().1)
            .json(&json!({ "Name": "other", "Password": "pw" }))
            .await;
        let other_id = other.json::<serde_json::Value>()["Id"]
            .as_str()
            .unwrap()
            .to_string();

        server
            .post(&format!("/users/{other_id}/favoriteitems/{}", item.id))
            .add_header(auth().0, auth().1)
            .await;

        // The admin who issued the call must not have been marked.
        let mine = server
            .get(&format!("/items/{}", item.id))
            .add_header(auth().0, auth().1)
            .await;
        assert_eq!(
            mine.json::<serde_json::Value>()["UserData"]["IsFavorite"],
            false,
            "the caller was marked instead of the target"
        );
    }

    /// GHSA-3hq2: a disabled account can't sign in, and a token it already
    /// has stops working, as in Jellyfin.
    #[tokio::test]
    async fn a_disabled_user_cannot_sign_in_or_use_a_token() {
        let (server, ctx, token) = authenticated_server().await;
        let admin = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        server
            .post("/users/new")
            .add_header(http::header::AUTHORIZATION, admin.clone())
            .json(&json!({ "Name": "kid", "Password": "pw" }))
            .await;
        let sign_in = || {
            server
                .post("/users/authenticatebyname")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_static(AUTH_HEADER),
                )
                .json(&json!({ "Username": "kid", "Pw": "pw" }))
        };
        let kid_token = sign_in()
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let kid = HeaderValue::from_str(&auth_header_with_token(&kid_token)).unwrap();
        server
            .get("/users/me")
            .add_header(http::header::AUTHORIZATION, kid.clone())
            .await
            .assert_status_ok();

        let mut user = db::User::get_by_username(
            &ctx.0
                .db,
            "kid",
        )
        .await
        .unwrap()
        .unwrap();
        let mut policy = user
            .policy
            .clone()
            .map(|p| p.0)
            .unwrap_or_default();
        policy.is_disabled = true;
        user.policy = Some(sqlx::types::Json(policy));
        user.save(
            &ctx.0
                .db,
        )
        .await
        .unwrap();

        server
            .get("/users/me")
            .add_header(http::header::AUTHORIZATION, kid)
            .expect_failure()
            .await
            .assert_status(http::StatusCode::UNAUTHORIZED);
        sign_in()
            .expect_failure()
            .await
            .assert_status(http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_non_admin_cannot_favorite_for_someone_else() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let admin_auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        server
            .post("/users/new")
            .add_header(admin_auth().0, admin_auth().1)
            .json(&json!({ "Name": "regular", "Password": "pw" }))
            .await;
        let login = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "regular", "Pw": "pw" }))
            .await;
        let user_token = login.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();

        // The admin's own id, not the caller's: targeting yourself is allowed.
        let admin = server
            .get("/users/me")
            .add_header(admin_auth().0, admin_auth().1)
            .await;
        let target = admin.json::<serde_json::Value>()["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let resp = server
            .post(&format!("/users/{target}/favoriteitems/{}", item.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&user_token)).unwrap(),
            )
            .expect_failure()
            .await;
        assert_eq!(resp.status_code(), http::StatusCode::FORBIDDEN);
    }

    /// GHSA-hm68: a user's avatar can only be changed or removed by that
    /// user or an admin, and only for a user that exists.
    #[tokio::test]
    async fn only_the_user_or_an_admin_changes_an_avatar() {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
        let (server, _ctx, token) = authenticated_server().await;
        let header = |token: &str| {
            HeaderValue::from_str(&auth_header_with_token(token)).unwrap()
        };
        let mut ids = vec![];
        let mut tokens = vec![];
        for name in ["alice", "bob"] {
            let created = server
                .post("/users/new")
                .add_header(http::header::AUTHORIZATION, header(&token))
                .json(&json!({ "Name": name, "Password": "pw" }))
                .await;
            ids.push(
                created.json::<serde_json::Value>()["Id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
            let login = server
                .post("/users/authenticatebyname")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_static(AUTH_HEADER),
                )
                .json(&json!({ "Username": name, "Pw": "pw" }))
                .await;
            tokens.push(
                login.json::<serde_json::Value>()["AccessToken"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let (alice, bob) = (&tokens[0], &ids[1]);

        for path in [
            format!("/users/{bob}/images/primary"),
            format!("/users/{bob}/images/primary/0"),
        ] {
            server
                .post(&path)
                .add_header(http::header::AUTHORIZATION, header(alice))
                .text(PNG)
                .expect_failure()
                .await
                .assert_status(http::StatusCode::FORBIDDEN);
            server
                .delete(&path)
                .add_header(http::header::AUTHORIZATION, header(alice))
                .expect_failure()
                .await
                .assert_status(http::StatusCode::FORBIDDEN);
        }
        server
            .get(&format!("/users/{bob}/images/primary"))
            .expect_failure()
            .await
            .assert_status(http::StatusCode::NOT_FOUND);

        // Her own avatar, and an admin for anyone.
        server
            .post(&format!("/users/{}/images/primary", ids[0]))
            .add_header(http::header::AUTHORIZATION, header(alice))
            .text(PNG)
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        server
            .post(&format!("/users/{bob}/images/primary"))
            .add_header(http::header::AUTHORIZATION, header(&token))
            .text(PNG)
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        // No file for a user that doesn't exist.
        server
            .post(&format!("/users/{}/images/primary", uuid::Uuid::new_v4()))
            .add_header(http::header::AUTHORIZATION, header(&token))
            .text(PNG)
            .expect_failure()
            .await
            .assert_status(http::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn favoriting_yourself_still_works_on_both_routes() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
        };

        let resp = server
            .post(&format!("/userfavoriteitems/{}", item.id))
            .add_header(auth().0, auth().1)
            .await;
        assert_eq!(resp.json::<serde_json::Value>()["IsFavorite"], true);

        let resp = server
            .delete(&format!("/userfavoriteitems/{}", item.id))
            .add_header(auth().0, auth().1)
            .await;
        assert_eq!(resp.json::<serde_json::Value>()["IsFavorite"], false);
    }

    #[tokio::test]
    async fn post_delete_unfavorite_alias() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = auth_header_with_token(&token);
        let user_id = get_user_id(&server, &auth).await;
        let auth_hdr = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
        };

        server
            .post(&format!("/users/{user_id}/favoriteitems/{}", item.id))
            .add_header(auth_hdr().0, auth_hdr().1)
            .await;

        let resp = server
            .post(&format!(
                "/users/{user_id}/favoriteitems/{}/delete",
                item.id
            ))
            .add_header(auth_hdr().0, auth_hdr().1)
            .await;
        assert_eq!(resp.status_code(), http::StatusCode::OK);
        assert_eq!(resp.json::<serde_json::Value>()["IsFavorite"], false);
    }

    /// Watchlist and ignore are per-user marks: they show on `BaseItemDto`
    /// under `Remux`, filter `/Items` (as `Filters=` values or `IsWatchlist=` /
    /// `IsIgnored=`) and never leak to another user.
    #[tokio::test]
    async fn watchlist_and_ignored_marks_filter_items_per_user() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = auth_header_with_token(&token);
        let user_id = get_user_id(&server, &auth).await;
        let movie = |title: &str, imdb: &str| {
            let external_ids = db::ExternalIds {
                imdb: db::NonEmptyString::try_new(imdb.to_string()).ok(),
                ..Default::default()
            };
            db::Media {
                id: Uuid::from(&db::MediaIdRaw {
                    kind: db::MediaKind::Movie,
                    external_ids: external_ids.clone(),
                    season: None,
                    episode: None,
                }),
                title: title.into(),
                kind: db::MediaKind::Movie,
                external_ids,
                // Items released in the future are hidden from listings.
                released_at: Some(
                    chrono::Utc::now().naive_utc() - chrono::Duration::days(365),
                ),
                ..Default::default()
            }
        };
        let (mut a, mut b, mut c) = (
            movie("Alpha", "tt3300001"),
            movie("Bravo", "tt3300002"),
            movie("Charlie", "tt3300003"),
        );
        for m in [&mut a, &mut b, &mut c] {
            m.save(db)
                .await
                .unwrap();
        }
        let hdr = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
        };

        let resp = server
            .post(&format!("/remux/users/{user_id}/watchlist/{}", a.id))
            .add_header(hdr().0, hdr().1)
            .await;
        assert_eq!(resp.status_code(), http::StatusCode::OK);
        let flags = resp.json::<serde_json::Value>();
        assert_eq!(flags["Watchlist"], true);
        assert_eq!(flags["Ignored"], false);
        let resp = server
            .post(&format!("/remux/users/{user_id}/ignored/{}", b.id))
            .add_header(hdr().0, hdr().1)
            .await;
        assert_eq!(resp.json::<serde_json::Value>()["Ignored"], true);

        let titles = |query: &'static [(&'static str, &'static str)]| {
            let server = &server;
            let auth = &auth;
            let uid = &user_id;
            async move {
                let mut req = server
                    .get("/items")
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(auth).unwrap(),
                    )
                    .add_query_param("Recursive", "true")
                    .add_query_param("SortBy", "SortName")
                    .add_query_param("userId", uid.as_str());
                for (k, v) in query {
                    req = req.add_query_param(*k, *v);
                }
                let body = req
                    .await
                    .json::<serde_json::Value>();
                body["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| {
                        i["Name"]
                            .as_str()
                            .unwrap()
                            .to_string()
                    })
                    // The test server also lists seeded views.
                    .filter(|name| {
                        ["Alpha", "Bravo", "Charlie"].contains(&name.as_str())
                    })
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(titles(&[]).await, ["Alpha", "Bravo", "Charlie"]);
        assert_eq!(titles(&[("Filters", "IsWatchlist")]).await, ["Alpha"]);
        assert_eq!(titles(&[("IsWatchlist", "true")]).await, ["Alpha"]);
        assert_eq!(
            titles(&[("IsWatchlist", "false")]).await,
            ["Bravo", "Charlie"]
        );
        assert_eq!(titles(&[("Filters", "IsIgnored")]).await, ["Bravo"]);
        assert_eq!(
            titles(&[("IsIgnored", "false")]).await,
            ["Alpha", "Charlie"]
        );
        assert_eq!(
            titles(&[("Filters", "IsFavorite")]).await,
            Vec::<String>::new()
        );

        // The marks ride on every item under `Remux`.
        let body = server
            .get("/items")
            .add_header(hdr().0, hdr().1)
            .add_query_param("Recursive", "true")
            .await
            .json::<serde_json::Value>();
        let mark = |name: &str, key: &str| {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["Name"] == name)
                .unwrap()["Remux"][key]
                .clone()
        };
        assert_eq!(mark("Alpha", "Watchlist"), true);
        assert_eq!(mark("Alpha", "Ignored"), false);
        assert_eq!(mark("Bravo", "Ignored"), true);
        assert_eq!(mark("Charlie", "Watchlist"), false);

        // Another user sees none of it.
        let mut other = db::User::new_with_password(
            String::new(),
            "flag-other".into(),
            "test",
            None,
        )
        .unwrap();
        other
            .save(db)
            .await
            .unwrap();
        let other_state = db::UserMediaState::get_or_new(db, &other, &a)
            .await
            .unwrap();
        assert!(!other_state.watchlist && !other_state.ignored);

        // Removing the marks clears them again.
        server
            .delete(&format!("/remux/users/{user_id}/watchlist/{}", a.id))
            .add_header(hdr().0, hdr().1)
            .await;
        server
            .delete(&format!("/remux/users/{user_id}/ignored/{}", b.id))
            .add_header(hdr().0, hdr().1)
            .await;
        assert!(
            titles(&[("Filters", "IsWatchlist")])
                .await
                .is_empty()
        );
        assert!(
            titles(&[("Filters", "IsIgnored")])
                .await
                .is_empty()
        );
    }

    /// `Filters=Likes` and `Filters=Dislikes` filter on the personal rating the
    /// way Jellyfin's `IsLiked` does: liked is a rating of at least 6.5,
    /// disliked is everything else, unrated items included.
    #[tokio::test]
    async fn likes_and_dislikes_filters_follow_the_rating() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = auth_header_with_token(&token);
        let user_id = get_user_id(&server, &auth).await;
        let hdr = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
        };
        let names = ["Alpha", "Bravo", "Charlie", "Delta"];
        let mut ids = Vec::new();
        for (i, title) in names
            .iter()
            .enumerate()
        {
            let external_ids = db::ExternalIds {
                imdb: db::NonEmptyString::try_new(format!("tt340000{i}")).ok(),
                ..Default::default()
            };
            let mut movie = db::Media {
                id: Uuid::from(&db::MediaIdRaw {
                    kind: db::MediaKind::Movie,
                    external_ids: external_ids.clone(),
                    season: None,
                    episode: None,
                }),
                title: title.to_string(),
                kind: db::MediaKind::Movie,
                external_ids,
                released_at: Some(
                    chrono::Utc::now().naive_utc() - chrono::Duration::days(365),
                ),
                ..Default::default()
            };
            movie
                .save(db)
                .await
                .unwrap();
            ids.push(movie.id);
        }
        // Alpha liked (10), Bravo disliked (1), Charlie rated 7 (above the
        // like threshold), Delta never rated.
        for (id, query) in [
            (ids[0], "likes=true"),
            (ids[1], "likes=false"),
            (ids[2], "rating=7"),
        ] {
            server
                .post(&format!("/useritems/{id}/rating?{query}"))
                .add_header(hdr().0, hdr().1)
                .await
                .assert_status_ok();
        }

        let titles = |filter: &'static str| {
            let server = &server;
            let auth = &auth;
            let uid = &user_id;
            async move {
                let body = server
                    .get("/items")
                    .add_header(
                        http::header::AUTHORIZATION,
                        HeaderValue::from_str(auth).unwrap(),
                    )
                    .add_query_param("Recursive", "true")
                    .add_query_param("SortBy", "SortName")
                    .add_query_param("userId", uid.as_str())
                    .add_query_param("Filters", filter)
                    .await
                    .json::<serde_json::Value>();
                body["Items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| {
                        i["Name"]
                            .as_str()
                            .unwrap()
                            .to_string()
                    })
                    // The test server also lists seeded views.
                    .filter(|name| names.contains(&name.as_str()))
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(titles("Likes").await, ["Alpha", "Charlie"]);
        assert_eq!(titles("Dislikes").await, ["Bravo", "Delta"]);
    }

    /// Another update to the same row (here a played-state change) must not
    /// wipe the watchlist and ignore marks.
    #[tokio::test]
    async fn other_state_updates_keep_watchlist_and_ignored() {
        let (_server, guard, _token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut media = db::Media {
            id: Uuid::new_v4(),
            title: "Keeper".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt3300010".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        media
            .save(db)
            .await
            .unwrap();
        media
            .set_user_flag(db, &user, db::UserFlag::Watchlist, true)
            .await
            .unwrap();
        let first = media
            .set_user_flag(db, &user, db::UserFlag::Ignored, true)
            .await
            .unwrap();
        let added = first
            .watchlisted_at
            .expect("watchlist keeps when it was added");
        // Adding again keeps the original time instead of moving to the front.
        let again = media
            .set_user_flag(db, &user, db::UserFlag::Watchlist, true)
            .await
            .unwrap();
        assert_eq!(again.watchlisted_at, Some(added));

        media
            .mark_played(db, &user, false, None)
            .await
            .unwrap();
        let state = db::UserMediaState::get_or_new(db, &user, &media)
            .await
            .unwrap();
        assert!(state.watchlist && state.ignored);
        assert_eq!(state.watchlisted_at, Some(added));
        assert!(state.play_count > 0);
    }

    /// `LastPlayedDate` is served as UTC, so marking an item played must store
    /// UTC too. Storing local time put manual marks hours off on servers with a
    /// non-UTC `TZ` (an hour in the future under `TZ=Europe/Berlin`).
    #[tokio::test]
    async fn mark_played_stores_utc() {
        use chrono::Utc;
        let (_server, guard, _token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut media = db::Media {
            id: Uuid::new_v4(),
            title: "Clock".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt3300011".to_string()).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        media
            .save(db)
            .await
            .unwrap();
        let state = media
            .mark_played(db, &user, false, None)
            .await
            .unwrap();
        let played_at = state
            .played_at
            .expect("marking played sets played_at");
        let drift = (played_at - Utc::now().naive_utc())
            .num_seconds()
            .abs();
        assert!(
            drift < 60,
            "played_at {played_at} is {drift}s away from UTC now"
        );
    }

    /// Marking an item unplayed clears its last played date with the rest of
    /// its played state, as Jellyfin's `ResetPlayedState` does, both for the
    /// item itself and for the episodes under it.
    #[tokio::test]
    async fn mark_unplayed_clears_last_played_date() {
        use chrono::Utc;
        let (_server, guard, _token) = authenticated_server().await;
        let ctx = &guard.0;
        let db = &ctx.db;
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let episode = crate::integration_test::seed_episode(ctx).await;
        let series = db::Media::get_by_id(
            db,
            &episode
                .grandparent_id
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        let now = Utc::now().naive_utc();
        for media in [&series, &episode] {
            let mut state = db::UserMediaState::get_or_new(db, &user, media)
                .await
                .unwrap();
            state.play_count = 1;
            state.played_at = Some(now);
            state.last_played_at = Some(now);
            state
                .save(db)
                .await
                .unwrap();
        }

        series
            .mark_unplayed(db, &user, true)
            .await
            .unwrap();

        for media in [&series, &episode] {
            let state = db::UserMediaState::get_by_user_and_media(db, &user, media)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state.play_count, 0, "{}", media.title);
            assert_eq!(state.last_played_at, None, "{}", media.title);
        }
    }

    #[tokio::test]
    async fn post_delete_unplayed_alias() {
        let (server, ctx, token) = authenticated_server().await;
        let item = insert_test_source(&ctx.0).await;
        let auth = auth_header_with_token(&token);
        let user_id = get_user_id(&server, &auth).await;
        let auth_hdr = || {
            (
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
        };

        server
            .post(&format!("/users/{user_id}/playeditems/{}", item.id))
            .add_header(auth_hdr().0, auth_hdr().1)
            .await;

        let resp = server
            .post(&format!("/users/{user_id}/playeditems/{}/delete", item.id))
            .add_header(auth_hdr().0, auth_hdr().1)
            .await;
        assert_eq!(resp.status_code(), http::StatusCode::OK);
        assert_eq!(resp.json::<serde_json::Value>()["Played"], false);
    }

    async fn insert_promoted_collection(
        ctx: &crate::AppContext,
        title: &str,
    ) -> db::Media {
        let m = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Collection,
            promoted: true,
            ..Default::default()
        };
        db::Media::upsert(&ctx.db, &[m.clone()])
            .await
            .unwrap();
        m
    }

    async fn get_user_id(server: &axum_test::TestServer, auth: &str) -> String {
        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(auth).unwrap(),
            )
            .await;
        resp.json::<serde_json::Value>()["Id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// `MyMediaExcludes` hides views; `includeHidden=true` restores them.
    #[tokio::test]
    async fn test_userviews_my_media_excludes() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let visible = insert_promoted_collection(&ctx.0, "Visible").await;
        let hidden = insert_promoted_collection(&ctx.0, "Hidden").await;

        let user_id = get_user_id(&server, &auth).await;
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleMode": "Default",
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "MyMediaExcludes": [hidden.id.to_string()]
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let parse_ids = |body: &serde_json::Value| -> Vec<Uuid> {
            body["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| {
                    v["Id"]
                        .as_str()
                        .and_then(|s| Uuid::parse_str(s).ok())
                })
                .collect()
        };

        let ids = parse_ids(&resp.json::<serde_json::Value>());
        assert!(ids.contains(&visible.id), "visible view missing");
        assert!(!ids.contains(&hidden.id), "excluded view leaked");

        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .add_query_params(&[("includeHidden", "true")])
            .await;
        resp.assert_status_ok();
        let ids_all = parse_ids(&resp.json::<serde_json::Value>());
        assert!(
            ids_all.contains(&hidden.id),
            "hidden view not restored by includeHidden=true"
        );
    }

    /// `EnableAllFolders=false` restricts results to `EnabledFolders`.
    #[tokio::test]
    async fn test_userviews_enabled_folders_policy() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let allowed = insert_promoted_collection(&ctx.0, "Allowed").await;
        let blocked = insert_promoted_collection(&ctx.0, "Blocked").await;

        let user_id = get_user_id(&server, &auth).await;

        server
            .post(&format!("/users/{}/policy", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "IsAdministrator": true,
                "EnableAllFolders": false,
                "EnabledFolders": [allowed.id.to_string()],
                "AuthenticationProviderId": "Default",
                "PasswordResetProviderId": "Default"
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let ids: Vec<Uuid> = resp.json::<serde_json::Value>()["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v["Id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
            })
            .collect();
        assert!(ids.contains(&allowed.id), "allowed folder missing");
        assert!(!ids.contains(&blocked.id), "blocked folder leaked");
    }

    /// `OrderedViews` controls the returned order, including simple (non-hyphenated) UUIDs.
    #[tokio::test]
    async fn test_userviews_ordered_views() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let first = insert_promoted_collection(&ctx.0, "First").await;
        let second = insert_promoted_collection(&ctx.0, "Second").await;

        let user_id = get_user_id(&server, &auth).await;
        // Use simple (non-hyphenated) UUIDs in the saved config to verify normalization.
        let second_simple = second
            .id
            .to_string()
            .replace('-', "");
        let first_simple = first
            .id
            .to_string()
            .replace('-', "");
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleMode": "Default",
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "OrderedViews": [second_simple, first_simple]
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let ids: Vec<Uuid> = resp.json::<serde_json::Value>()["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v["Id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
            })
            .collect();

        let pos_first = ids
            .iter()
            .position(|id| *id == first.id);
        let pos_second = ids
            .iter()
            .position(|id| *id == second.id);
        assert!(
            pos_second < pos_first,
            "OrderedViews ordering not respected"
        );
    }

    /// With `ForceDefaultViewOrder` on, a user's saved `OrderedViews` is ignored by
    /// `/userviews` and replaced in the user DTO by the same default order; the
    /// stored override is untouched and applies again once the setting is off.
    #[tokio::test]
    async fn force_default_view_order_ignores_saved_user_order() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let first = insert_promoted_collection(&ctx.0, "First").await;
        let second = insert_promoted_collection(&ctx.0, "Second").await;
        let user_id = get_user_id(&server, &auth).await;

        async fn view_ids(server: &axum_test::TestServer, auth: &str) -> Vec<Uuid> {
            server
                .get("/userviews")
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(auth).unwrap(),
                )
                .await
                .json::<serde_json::Value>()["Items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| {
                    v["Id"]
                        .as_str()
                        .and_then(|s| Uuid::parse_str(s).ok())
                })
                .collect()
        }

        let default_ids = view_ids(&server, &auth).await;
        // Save the reverse of the default so the override is observable.
        let mut reversed = default_ids.clone();
        reversed.reverse();
        assert_ne!(reversed, default_ids);
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleMode": "Default",
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "OrderedViews": reversed
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        assert_eq!(view_ids(&server, &auth).await, reversed);

        let mut cfg = db::Settings::get_config_or_default(
            &ctx.0
                .db,
        )
        .await;
        cfg.force_default_view_order = Some(true);
        db::Settings::set_config(
            &ctx.0
                .db,
            &cfg,
        )
        .await
        .unwrap();

        assert_eq!(view_ids(&server, &auth).await, default_ids);
        let default_strings: Vec<String> = default_ids
            .iter()
            .map(|id| {
                id.simple()
                    .to_string()
            })
            .collect();
        let me = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json::<serde_json::Value>();
        let reported: Vec<String> = me["Configuration"]["OrderedViews"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(str::to_string)
            })
            .collect();
        // Compare the serialized strings, not parsed UUIDs: clients match on text.
        assert_eq!(reported, default_strings);
        let listed = server
            .get("/users")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await
            .json::<serde_json::Value>();
        let listed_order: Vec<String> = listed[0]["Configuration"]["OrderedViews"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(listed_order, default_strings);
        assert!(
            reported.contains(
                &first
                    .id
                    .simple()
                    .to_string()
            ) && reported.contains(
                &second
                    .id
                    .simple()
                    .to_string()
            )
        );

        // Reading the forced config and saving it back after an unrelated edit
        // must not overwrite the stored personal order.
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": false,
                "SubtitleMode": "Default",
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "OrderedViews": reported
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        cfg.force_default_view_order = Some(false);
        db::Settings::set_config(
            &ctx.0
                .db,
            &cfg,
        )
        .await
        .unwrap();
        assert_eq!(view_ids(&server, &auth).await, reversed);
    }

    /// Saving `OrderedViews` that exactly restates the current default order
    /// (DB order for two rows with no explicit `sort_order`) must be stored
    /// as empty, not verbatim — otherwise a client that re-posts its full
    /// config without the user touching the order freezes them out of any
    /// order the admin sets later, since a non-empty `OrderedViews` always
    /// wins over the live default.
    #[tokio::test]
    async fn saving_the_default_order_verbatim_is_stored_as_no_override() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let first = insert_promoted_collection(&ctx.0, "First").await;
        let second = insert_promoted_collection(&ctx.0, "Second").await;
        let user_id = get_user_id(&server, &auth).await;

        // Read the default order back rather than assuming DB insertion
        // order, so this test doesn't depend on an implementation detail of
        // `exclude_childless`/DisplayOrder tie-breaking.
        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        let default_ids: Vec<String> = resp.json::<serde_json::Value>()["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v["Id"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        // `/userviews` serializes ids in simple (no-dash) form; `Uuid::to_string`
        // is hyphenated — compare via `.simple()` rather than raw strings.
        assert!(
            default_ids.contains(
                &first
                    .id
                    .simple()
                    .to_string()
            ) && default_ids.contains(
                &second
                    .id
                    .simple()
                    .to_string()
            ),
            "both seeded collections should appear in the default order"
        );

        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleMode": "Default",
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "OrderedViews": default_ids
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let user: serde_json::Value = resp.json();
        assert_eq!(
            user["Configuration"]["OrderedViews"],
            serde_json::json!([]),
            "restating the default order verbatim must be stored as no override"
        );
    }

    /// `OrderedViews` is a priority list, not a required full permutation:
    /// `userviews` puts listed ids first and leaves everything else in its
    /// default relative order. A partial list naming only the item that's
    /// already first in the default order has no actual effect, and must
    /// collapse to "no override" exactly like restating the full list would.
    #[tokio::test]
    async fn saving_a_no_op_partial_order_is_stored_as_no_override() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        insert_promoted_collection(&ctx.0, "First").await;
        insert_promoted_collection(&ctx.0, "Second").await;
        let user_id = get_user_id(&server, &auth).await;

        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        let default_ids: Vec<String> = resp.json::<serde_json::Value>()["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v["Id"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert!(
            default_ids.len() >= 2,
            "need at least two default views for a partial list to be meaningful"
        );

        // Naming only the item already in first place changes nothing.
        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleMode": "Default",
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "OrderedViews": [default_ids[0].clone()]
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let user: serde_json::Value = resp.json();
        assert_eq!(
            user["Configuration"]["OrderedViews"],
            serde_json::json!([]),
            "a partial list with no effect on the actual order must be stored as no override"
        );
    }

    /// A genuinely custom order (not equal to the default) must still be
    /// persisted exactly as posted.
    #[tokio::test]
    async fn saving_a_real_custom_order_is_persisted_verbatim() {
        let (server, ctx, token) = authenticated_server().await;
        let auth = auth_header_with_token(&token);

        let first = insert_promoted_collection(&ctx.0, "First").await;
        let second = insert_promoted_collection(&ctx.0, "Second").await;
        let user_id = get_user_id(&server, &auth).await;

        // Fetched before saving anything, so it reflects the un-overridden
        // default — reversing it below is then guaranteed to differ from it
        // for two distinct rows, regardless of tie-break rules.
        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        let mut custom: Vec<String> = resp.json::<serde_json::Value>()["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v["Id"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert!(
            custom.contains(
                &first
                    .id
                    .simple()
                    .to_string()
            ) && custom.contains(
                &second
                    .id
                    .simple()
                    .to_string()
            ),
            "both seeded collections should appear in the default order"
        );
        custom.reverse();

        server
            .post(&format!("/users/{}/configuration", user_id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .json(&json!({
                "PlayDefaultAudioTrack": true,
                "SubtitleMode": "Default",
                "HidePlayedInLatest": true,
                "RememberAudioSelections": true,
                "RememberSubtitleSelections": true,
                "EnableNextEpisodeAutoPlay": true,
                "OrderedViews": custom
            }))
            .await
            .assert_status(http::StatusCode::NO_CONTENT);

        let resp = server
            .get("/users/me")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let user: serde_json::Value = resp.json();
        let stored: Vec<String> = user["Configuration"]["OrderedViews"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(
            stored, custom,
            "a genuinely custom order must be stored verbatim"
        );
    }

    /// A "Watched" smart collection must not appear for a user who has no watched
    /// items, even when another user has watched items that would match the filter.
    #[tokio::test]
    async fn test_userviews_watched_not_leaked() {
        use remux_sdks::remux::{CollectionFilter, FilterGroup, FilterRule};

        let (server, ctx, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);

        // Insert a playable item.
        let item = insert_test_source(&ctx.0).await;

        // Insert a promoted smart collection that only shows watched items.
        let watched_col = {
            let mut m = db::Media {
                title: "Watched".to_string(),
                kind: db::MediaKind::Collection,
                collection_kind: Some(db::CollectionKind::Smart),
                promoted: true,
                collection_smart_filter: Some(CollectionFilter {
                    groups: vec![FilterGroup {
                        rules: vec![FilterRule::Played { value: true }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            };
            m.save(
                &ctx.0
                    .db,
            )
            .await
            .unwrap();
            m
        };

        // Create a second (non-admin) user.
        let user2_resp = server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .json(&json!({ "Name": "user2", "Password": "user2" }))
            .await;
        user2_resp.assert_status_ok();

        let user2_token = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": "user2", "Pw": "user2" }))
            .await
            .json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let user2_auth = auth_header_with_token(&user2_token);

        let admin_id = get_user_id(&server, &admin_auth).await;

        // Admin watches the item; user2 has not.
        server
            .post(&format!("/users/{}/playeditems/{}", admin_id, item.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .await;

        // User2's /userviews must NOT include the Watched collection.
        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&user2_auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let ids: Vec<Uuid> = resp.json::<serde_json::Value>()["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v["Id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
            })
            .collect();
        assert!(
            !ids.contains(&watched_col.id),
            "Watched collection leaked from admin into user2's views"
        );

        let user2_id = get_user_id(&server, &user2_auth).await;

        // Now user2 watches the item.
        server
            .post(&format!("/users/{}/playeditems/{}", user2_id, item.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&user2_auth).unwrap(),
            )
            .await
            .assert_status_ok();

        // User2's /userviews must now include the Watched collection.
        let resp = server
            .get("/userviews")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&user2_auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let ids: Vec<Uuid> = resp.json::<serde_json::Value>()["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| {
                v["Id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
            })
            .collect();
        assert!(
            ids.contains(&watched_col.id),
            "Watched collection missing after user2 watches an item"
        );
    }

    /// Creates a regular user and logs them in, returning `(id, token)`.
    async fn regular_user(
        server: &axum_test::TestServer,
        admin_auth: &str,
        name: &str,
    ) -> (String, String) {
        let created = server
            .post("/users/new")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(admin_auth).unwrap(),
            )
            .json(&json!({ "Name": name, "Password": "pw" }))
            .await;
        created.assert_status_ok();
        let id = created.json::<serde_json::Value>()["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let login = server
            .post("/users/authenticatebyname")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_static(AUTH_HEADER),
            )
            .json(&json!({ "Username": name, "Pw": "pw" }))
            .await;
        let token = login.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        (id, token)
    }

    fn item_ids(items: &serde_json::Value) -> Vec<String> {
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// An API key authenticates as the first admin. As on Jellyfin, a
    /// `{userId}` path segment or `userId` query names the user the lists are
    /// for: their resume points, next up, favourites, latest and views.
    #[tokio::test]
    async fn an_api_key_reads_the_named_users_lists() {
        use crate::api::shows::test::{insert_series_with_episodes, insert_state};
        use remux_sdks::remux::{CollectionFilter, FilterGroup, FilterRule};

        let (server, guard, admin_token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let admin_auth = auth_header_with_token(&admin_token);
        let (kid, _) = regular_user(&server, &admin_auth, "kid").await;
        let kid_uuid: Uuid = kid
            .parse()
            .unwrap();

        let resp = server
            .post("/auth/keys?app=companion")
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .await;
        resp.assert_status_ok();
        let key = resp
            .json::<crate::api::AuthenticationInfo>()
            .access_token
            .expect("a new key returns its token");
        let get = |path: String| {
            server
                .get(&path)
                .add_header("X-Emby-Token", HeaderValue::from_str(&key).unwrap())
        };

        let now = chrono::Utc::now().naive_utc();
        let external_ids = db::ExternalIds {
            imdb: db::NonEmptyString::try_new("tt4400001".to_string()).ok(),
            ..Default::default()
        };
        let mut movie = db::Media {
            title: "Half Watched".into(),
            kind: db::MediaKind::Movie,
            external_ids,
            released_at: Some(now - chrono::Duration::days(365)),
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();
        insert_state(db, kid_uuid, movie.id, 0, 100, Some(now), Some(now)).await;
        let (series, episodes) =
            insert_series_with_episodes(db, "KidSeries", &["Ep1", "Ep2"]).await;
        insert_state(db, kid_uuid, episodes[0].id, 1, 0, Some(now), Some(now)).await;
        server
            .post(&format!("/users/{kid}/favoriteitems/{}", movie.id))
            .add_header(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&admin_auth).unwrap(),
            )
            .await
            .assert_status_ok();
        // Lists only for a user who has watched something: the kid.
        let mut watched = db::Media {
            title: "Watched".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Smart),
            promoted: true,
            collection_smart_filter: Some(CollectionFilter {
                groups: vec![FilterGroup {
                    rules: vec![FilterRule::Played { value: true }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        watched
            .save(db)
            .await
            .unwrap();
        let simple = |id: Uuid| {
            id.simple()
                .to_string()
        };
        let movie_id = simple(movie.id);

        let resume = get(format!("/users/{kid}/items/resume")).await;
        resume.assert_status_ok();
        assert_eq!(
            item_ids(&resume.json::<serde_json::Value>()["Items"]),
            [movie_id.clone()]
        );
        let resume = get(format!("/useritems/resume?userId={kid}")).await;
        assert_eq!(
            item_ids(&resume.json::<serde_json::Value>()["Items"]),
            [movie_id.clone()]
        );

        let next_up = get(format!("/shows/nextup?userId={kid}")).await;
        next_up.assert_status_ok();
        assert_eq!(
            item_ids(&next_up.json::<serde_json::Value>()["Items"]),
            [simple(episodes[1].id)]
        );

        for path in [
            format!("/users/{kid}/items?Recursive=true&Filters=IsFavorite"),
            format!("/items?userId={kid}&Recursive=true&Filters=IsFavorite"),
        ] {
            let favourites = get(path.clone()).await;
            favourites.assert_status_ok();
            assert_eq!(
                item_ids(&favourites.json::<serde_json::Value>()["Items"]),
                [movie_id.clone()],
                "{path}"
            );
        }

        // Latest of an auto-unplayed collection leaves out what the kid played.
        let mut seen = db::Media {
            title: "Seen".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt4400002".to_string()).ok(),
                ..Default::default()
            },
            released_at: Some(now - chrono::Duration::days(365)),
            ..Default::default()
        };
        seen.save(db)
            .await
            .unwrap();
        insert_state(db, kid_uuid, seen.id, 1, 0, Some(now), Some(now)).await;
        let mut unplayed = db::Media {
            title: "Unplayed".to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(db::CollectionKind::Manual),
            collection_latest_auto_unplayed: Some(true),
            ..Default::default()
        };
        unplayed
            .save(db)
            .await
            .unwrap();
        db::MediaRelation::add_collection_items(db, &unplayed.id, &[movie.id, seen.id])
            .await
            .unwrap();
        let latest = get(format!(
            "/users/{kid}/items/latest?parentId={}",
            unplayed.id
        ))
        .await;
        latest.assert_status_ok();
        assert_eq!(item_ids(&latest.json()), [movie_id.clone()]);
        let own = get(format!("/items/latest?parentId={}", unplayed.id)).await;
        assert_eq!(item_ids(&own.json()).len(), 2);

        let views = get(format!("/users/{kid}/views")).await;
        views.assert_status_ok();
        assert!(
            item_ids(&views.json::<serde_json::Value>()["Items"])
                .contains(&simple(watched.id))
        );

        let single = get(format!("/users/{kid}/items/{}", movie.id)).await;
        single.assert_status_ok();
        let single: serde_json::Value = single.json();
        assert_eq!(single["UserData"]["IsFavorite"], true);
        assert_eq!(single["UserData"]["PlaybackPositionTicks"], 1_000_000_000);

        for path in [
            format!("/useritems/{}/userdata?userId={kid}", movie.id),
            format!("/users/{kid}/items/{}/userdata", movie.id),
        ] {
            let data = get(path.clone()).await;
            data.assert_status_ok();
            let data = data.json::<serde_json::Value>();
            assert_eq!(data["IsFavorite"], true, "{path}");
            assert_eq!(data["PlaybackPositionTicks"], 1_000_000_000, "{path}");
        }
        // A series' counts are the kid's: one of two episodes played.
        let data = get(format!("/useritems/{}/userdata?userId={kid}", series.id)).await;
        data.assert_status_ok();
        assert_eq!(data.json::<serde_json::Value>()["UnplayedItemCount"], 1);
        let own = get(format!("/useritems/{}/userdata", movie.id)).await;
        own.assert_status_ok();
        assert_eq!(own.json::<serde_json::Value>()["IsFavorite"], false);

        // Without a user named, the key still reads the admin's own lists.
        let own = get("/useritems/resume".to_string()).await;
        assert!(item_ids(&own.json::<serde_json::Value>()["Items"]).is_empty());
        let own = get("/items?Recursive=true&Filters=IsFavorite".to_string()).await;
        assert!(item_ids(&own.json::<serde_json::Value>()["Items"]).is_empty());
        let own = get("/userviews".to_string()).await;
        assert!(
            !item_ids(&own.json::<serde_json::Value>()["Items"])
                .contains(&simple(watched.id))
        );
    }

    #[tokio::test]
    async fn a_non_admin_cannot_read_someone_elses_lists() {
        let (server, _guard, admin_token) = authenticated_server().await;
        let admin_auth = auth_header_with_token(&admin_token);
        let admin = get_user_id(&server, &admin_auth).await;
        let (me, token) = regular_user(&server, &admin_auth, "regular").await;
        let auth = auth_header_with_token(&token);

        for path in [
            format!("/users/{admin}/items/resume"),
            format!("/useritems/resume?userId={admin}"),
            format!("/shows/nextup?userId={admin}"),
            format!("/users/{admin}/items?Recursive=true&Filters=IsFavorite"),
            format!("/items?userId={admin}&Recursive=true&Filters=IsFavorite"),
            format!("/users/{admin}/items/latest"),
            format!("/users/{admin}/views"),
            format!("/userviews?userId={admin}"),
            format!("/movies/recommendations?userId={admin}"),
        ] {
            let resp = server
                .get(&path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .expect_failure()
                .await;
            assert_eq!(resp.status_code(), http::StatusCode::FORBIDDEN, "{path}");
        }

        // Naming yourself is fine.
        for path in [
            format!("/users/{me}/items/resume"),
            format!("/shows/nextup?userId={me}"),
            format!("/items?userId={me}&Recursive=true&Filters=IsFavorite"),
            format!("/users/{me}/views"),
        ] {
            server
                .get(&path)
                .add_header(
                    http::header::AUTHORIZATION,
                    HeaderValue::from_str(&auth).unwrap(),
                )
                .await
                .assert_status_ok();
        }
    }
}

#[cfg(test)]
mod played_items_signal_tests {
    use crate::{
        db,
        integration_test::{auth_header_with_token, authenticated_server},
    };
    use http::header::HeaderValue;
    use httpmock::{Method::POST, MockServer};
    use remux_sdks::remux::{HttpWebhookConfig, WebhookDestination, WebhookEvent};
    use sqlx::types::Json;
    use std::time::Duration;
    use uuid::Uuid;

    /// Every mark-played route has to reach the subscribers: a client built on
    /// `@jellyfin/sdk` marks items through `/UserPlayedItems/{id}`, the web
    /// client through `/Users/{id}/PlayedItems/{id}`. A `UserDataSaved`
    /// webhook must fire for both, for played and for unplayed.
    #[tokio::test]
    async fn every_mark_played_route_fires_user_data_saved() {
        let (server, guard, token) = authenticated_server().await;
        let db = &guard
            .0
            .db;
        let auth = HeaderValue::from_str(&auth_header_with_token(&token)).unwrap();
        let user: db::User = sqlx::query_as("SELECT * FROM users LIMIT 1")
            .fetch_one(db)
            .await
            .unwrap();
        let mut movie = db::Media {
            id: Uuid::new_v4(),
            title: "Movie".into(),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt3400001").ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        movie
            .save(db)
            .await
            .unwrap();

        let hook = MockServer::start_async().await;
        let played = hook
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/hook")
                    .body_contains("\"Played\":true");
                then.status(204);
            })
            .await;
        let unplayed = hook
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/hook")
                    .body_contains("\"Played\":false");
                then.status(204);
            })
            .await;
        db::Webhook {
            id: Uuid::new_v4(),
            name: "played".into(),
            enabled: true,
            destination: Json(WebhookDestination::Http(HttpWebhookConfig {
                url: hook.url("/hook"),
                ..Default::default()
            })),
            events: Json(vec![WebhookEvent::UserDataSaved]),
            send_all_properties: true,
            ..Default::default()
        }
        .save(db)
        .await
        .unwrap();

        let routes = [
            format!("/users/{}/playeditems/{}", user.id, movie.id),
            format!("/userplayeditems/{}", movie.id),
        ];
        let mut expected = 0;
        for route in &routes {
            server
                .post(route)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .assert_status_ok();
            server
                .delete(route)
                .add_header(http::header::AUTHORIZATION, auth.clone())
                .await
                .assert_status_ok();
            expected += 1;
            // Webhooks are delivered from a spawned task.
            for _ in 0..100 {
                if played
                    .hits_async()
                    .await
                    >= expected
                    && unplayed
                        .hits_async()
                        .await
                        >= expected
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(
                (
                    played
                        .hits_async()
                        .await,
                    unplayed
                        .hits_async()
                        .await
                ),
                (expected, expected),
                "{route} did not fire UserDataSaved for played and unplayed"
            );
        }
    }
}
