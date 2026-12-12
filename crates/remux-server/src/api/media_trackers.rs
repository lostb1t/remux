//! A user's connected tracking services (#207): list them with their health,
//! connect one through its device-code flow or with a pasted token, choose
//! what it is sent, and disconnect it.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use remux_macros::{delete, get, post, put};
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use crate::{
    AppContext, AppState, IntoApiError, OptionExt,
    addons::media_tracker::{
        AuthFlow, DeviceAuthPoll, MediaTrackerAddon, MediaTrackerCredentials,
        MediaTrackerCtx, MediaTrackerError, MediaTrackerEventKind,
    },
    db::{self, MediaTrackerStatus, UserMediaTracker, auth},
    services::media_tracker::import_history,
};
use axum_anyhow::ApiResult as Result;
use remux_sdks::remux::{
    TrackerConnection, TrackerDeviceCode, TrackerDevicePoll, TrackerDevicePollStatus,
};

/// Fields left out are left as they are.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTrackerRequest {
    #[serde(default)]
    pub event_filters: Option<Vec<MediaTrackerEventKind>>,
    #[serde(default)]
    pub mirror_unwatched: Option<bool>,
    /// Minutes to hold a finished watch; 0 turns the deferred push off.
    #[serde(default)]
    pub defer_minutes: Option<u32>,
    /// With a deferred push, leave out finishes that look like an app syncing
    /// an offline watch.
    #[serde(default)]
    pub skip_syncs: Option<bool>,
}

/// A day is longer than any watch needs to wait for another app to report.
const MAX_DEFER_MINUTES: u32 = 24 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAuthPollRequest {
    pub poll_token: String,
}

fn connection_dto(
    addon_id: Uuid,
    name: &str,
    addon: &dyn MediaTrackerAddon,
    tracker: Option<&UserMediaTracker>,
) -> TrackerConnection {
    let caps = addon.capabilities();
    TrackerConnection {
        addon_id,
        name: name.to_string(),
        auth_flow: caps.auth_flow,
        connect_fields: caps
            .connect_fields
            .clone(),
        status: tracker.map_or(MediaTrackerStatus::Disconnected, |t| t.status),
        last_success_at: tracker.and_then(|t| t.last_success_at),
        last_error_at: tracker.and_then(|t| t.last_error_at),
        last_error: tracker.and_then(|t| {
            t.last_error
                .clone()
        }),
        last_error_kind: tracker.and_then(|t| t.last_error_kind),
        event_filters: tracker.map_or_else(
            || {
                caps.default_event_filter
                    .clone()
            },
            |t| {
                t.event_filters
                    .clone()
            },
        ),
        supported_events: caps.supported_events,
        mirror_unwatched: tracker.is_some_and(|t| t.mirror_unwatched),
        can_defer: caps.deferred_push,
        defer_minutes: tracker.map_or(0, |t| t.defer_minutes as u32),
        skip_syncs: tracker.is_some_and(|t| t.skip_syncs),
    }
}

fn tracker_ctx(ctx: &AppContext) -> MediaTrackerCtx {
    MediaTrackerCtx {
        config: Arc::new(
            ctx.config
                .clone(),
        ),
    }
}

/// The enabled tracker addon `addon_id`, with its display name.
fn tracker_addon(
    state: &AppState,
    addon_id: Uuid,
) -> Result<(String, Arc<dyn MediaTrackerAddon>)> {
    let runtime = state
        .ctx
        .addons
        .get(addon_id)
        .context_not_found("tracker addon not found")?;
    let addon = state
        .ctx
        .addons
        .media_tracker_for(addon_id)
        .context_not_found("tracker addon not found")?;
    Ok((
        runtime
            .row
            .name,
        addon,
    ))
}

fn provider_error(e: MediaTrackerError) -> axum_anyhow::ApiError {
    let detail = e.to_string();
    anyhow::Error::from(e).context_bad_gateway(&detail)
}

/// Every enabled tracker addon and this user's connection to it.
#[get("/remux/users/{user_id}/trackers")]
pub async fn list_trackers(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
) -> Result<Json<Vec<TrackerConnection>>> {
    let connections = UserMediaTracker::list_for_user(
        &state
            .ctx
            .db,
        user.id,
    )
    .await?;
    let runtimes = state
        .ctx
        .addons
        .list();
    let dtos = runtimes
        .iter()
        .filter(|r| {
            r.row
                .enabled
        })
        .filter_map(|r| {
            let addon = r
                .caps
                .media_tracker
                .as_ref()?;
            let tracker = connections
                .iter()
                .find(|c| {
                    c.addon_id
                        == r.row
                            .id
                });
            Some(connection_dto(
                r.row
                    .id,
                &r.row
                    .name,
                addon.as_ref(),
                tracker,
            ))
        })
        .collect();
    Ok(Json(dtos))
}

/// Starts a device-code sign-in. The user enters `userCode` at
/// `verificationUrl`; the client then polls the poll endpoint.
#[post("/remux/users/{user_id}/trackers/{addon_id}/device")]
pub async fn begin_tracker_device_auth(
    State(state): State<AppState>,
    auth::TargetUser(_user): auth::TargetUser,
    Path((_, addon_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<TrackerDeviceCode>> {
    let (_, addon) = tracker_addon(&state, addon_id)?;
    if addon
        .capabilities()
        .auth_flow
        != AuthFlow::OAuthDeviceCode
    {
        return Err(anyhow::anyhow!("not a device-code tracker")
            .context_bad_request("this tracker does not sign in with a device code"));
    }
    let start = addon
        .begin_device_auth(&tracker_ctx(&state.ctx))
        .await
        .map_err(provider_error)?;
    Ok(Json(TrackerDeviceCode {
        verification_url: start.verification_url,
        user_code: start.user_code,
        poll_token: start.poll_token,
        interval: start
            .interval
            .as_secs(),
        expires_in: start
            .expires_in
            .as_secs(),
    }))
}

/// Checks a device-code sign-in. Once approved, the connection is stored
/// (replacing an earlier one, so this also reconnects an expired connection)
/// and its history is imported in the background.
#[post("/remux/users/{user_id}/trackers/{addon_id}/device/poll")]
pub async fn poll_tracker_device_auth(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, addon_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<DeviceAuthPollRequest>,
) -> Result<Json<TrackerDevicePoll>> {
    let (name, addon) = tracker_addon(&state, addon_id)?;
    let poll = addon
        .poll_device_auth(&req.poll_token, &tracker_ctx(&state.ctx))
        .await
        .map_err(provider_error)?;
    let creds = match poll {
        DeviceAuthPoll::Pending => {
            return Ok(Json(TrackerDevicePoll {
                status: TrackerDevicePollStatus::Pending,
                connection: None,
            }));
        }
        DeviceAuthPoll::Denied => {
            return Ok(Json(TrackerDevicePoll {
                status: TrackerDevicePollStatus::Denied,
                connection: None,
            }));
        }
        DeviceAuthPoll::Approved(creds) => creds,
    };

    let tracker =
        store_connection(&state, user.id, addon_id, addon.as_ref(), creds).await?;
    Ok(Json(TrackerDevicePoll {
        status: TrackerDevicePollStatus::Connected,
        connection: Some(connection_dto(
            addon_id,
            &name,
            addon.as_ref(),
            Some(&tracker),
        )),
    }))
}

/// Connects a tracker that signs in with a pasted value. The body holds the
/// tracker's `connectFields`; the tracker checks them before anything is
/// stored. Like the device-code poll, this replaces an earlier connection.
#[post("/remux/users/{user_id}/trackers/{addon_id}/token")]
pub async fn connect_tracker_with_token(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, addon_id)): Path<(Uuid, Uuid)>,
    Json(fields): Json<serde_json::Value>,
) -> Result<Json<TrackerConnection>> {
    let (name, addon) = tracker_addon(&state, addon_id)?;
    if addon
        .capabilities()
        .auth_flow
        != AuthFlow::Token
    {
        return Err(anyhow::anyhow!("not a token tracker")
            .context_bad_request("this tracker does not sign in with a token"));
    }
    // A rejected token is the user's to fix; an outage is the provider's.
    let creds = addon
        .connect_with_token(&fields, &tracker_ctx(&state.ctx))
        .await
        .map_err(|e| match e {
            MediaTrackerError::Permanent { .. } => {
                let detail = e.to_string();
                anyhow::Error::from(e).context_bad_request(&detail)
            }
            MediaTrackerError::Retryable { .. } => provider_error(e),
        })?;
    let tracker =
        store_connection(&state, user.id, addon_id, addon.as_ref(), creds).await?;
    Ok(Json(connection_dto(
        addon_id,
        &name,
        addon.as_ref(),
        Some(&tracker),
    )))
}

/// Stores a new connection, keeping what the user chose to send, and imports
/// its history in the background.
async fn store_connection(
    state: &AppState,
    user_id: Uuid,
    addon_id: Uuid,
    addon: &dyn MediaTrackerAddon,
    creds: MediaTrackerCredentials,
) -> Result<UserMediaTracker> {
    let caps = addon.capabilities();
    // Signing in again keeps what the user chose to send.
    let filters = UserMediaTracker::get_for_user_and_addon(
        &state
            .ctx
            .db,
        user_id,
        addon_id,
    )
    .await?
    .map_or(caps.default_event_filter, |t| t.event_filters);
    UserMediaTracker::new(user_id, addon_id, creds, filters)
        .upsert(
            &state
                .ctx
                .db,
        )
        .await?;
    // The upsert keeps an existing row's id, so read back the stored one.
    let tracker = UserMediaTracker::get_for_user_and_addon(
        &state
            .ctx
            .db,
        user_id,
        addon_id,
    )
    .await?
    .context_not_found("connection was not stored")?;

    if caps.history_import {
        let ctx = state
            .ctx
            .clone();
        let tracker = tracker.clone();
        tokio::spawn(async move {
            if let Err(e) = import_history(&ctx, &tracker).await {
                warn!(user = %tracker.user_id, addon = %tracker.addon_id, error = %e, "initial tracker import failed");
            }
        });
    }

    Ok(tracker)
}

/// Chooses what a connection is sent, e.g. `[]` to stop pushing while still
/// importing, and whether un-watched items are mirrored on import. Only events
/// the tracker supports are accepted.
#[put("/remux/users/{user_id}/trackers/{addon_id}")]
pub async fn update_tracker(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, addon_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<UpdateTrackerRequest>,
) -> Result<Json<TrackerConnection>> {
    let (name, addon) = tracker_addon(&state, addon_id)?;
    let caps = addon.capabilities();
    if let Some(kind) = req
        .event_filters
        .iter()
        .flatten()
        .find(|k| !caps.supports(**k))
    {
        let detail = format!("{kind} is not supported by this tracker");
        return Err(anyhow::anyhow!(detail.clone()).context_bad_request(&detail));
    }
    let tracker = UserMediaTracker::get_for_user_and_addon(
        &state
            .ctx
            .db,
        user.id,
        addon_id,
    )
    .await?
    .context_not_found("tracker is not connected")?;
    let mut tracker = tracker;
    if let Some(kinds) = req.event_filters {
        let mut filters = Vec::new();
        for kind in kinds {
            if !filters.contains(&kind) {
                filters.push(kind);
            }
        }
        UserMediaTracker::set_event_filters(
            &state
                .ctx
                .db,
            tracker.id,
            &filters,
        )
        .await?;
        tracker.event_filters = filters;
    }
    if let Some(on) = req
        .mirror_unwatched
        .filter(|on| *on != tracker.mirror_unwatched)
    {
        UserMediaTracker::set_mirror_unwatched(
            &state
                .ctx
                .db,
            tracker.id,
            on,
        )
        .await?;
        tracker.mirror_unwatched = on;
    }
    if let Some(minutes) = req
        .defer_minutes
        .filter(|m| i64::from(*m) != tracker.defer_minutes)
    {
        if minutes > MAX_DEFER_MINUTES
            || (minutes > 0
                && !addon
                    .capabilities()
                    .deferred_push)
        {
            let detail = format!(
                "a deferred push needs a tracker that supports it and at most {MAX_DEFER_MINUTES} minutes"
            );
            return Err(anyhow::anyhow!(detail.clone()).context_bad_request(&detail));
        }
        UserMediaTracker::set_defer_minutes(
            &state
                .ctx
                .db,
            tracker.id,
            i64::from(minutes),
        )
        .await?;
        tracker.defer_minutes = i64::from(minutes);
    }
    if let Some(on) = req
        .skip_syncs
        .filter(|on| *on != tracker.skip_syncs)
    {
        UserMediaTracker::set_skip_syncs(
            &state
                .ctx
                .db,
            tracker.id,
            on,
        )
        .await?;
        tracker.skip_syncs = on;
    }
    Ok(Json(connection_dto(
        addon_id,
        &name,
        addon.as_ref(),
        Some(&tracker),
    )))
}

/// Disconnects a tracker. The provider is asked to revoke the credentials,
/// but the connection is removed even when that fails.
#[delete("/remux/users/{user_id}/trackers/{addon_id}")]
pub async fn disconnect_tracker(
    State(state): State<AppState>,
    auth::TargetUser(user): auth::TargetUser,
    Path((_, addon_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode> {
    let tracker = UserMediaTracker::get_for_user_and_addon(
        &state
            .ctx
            .db,
        user.id,
        addon_id,
    )
    .await?
    .context_not_found("tracker is not connected")?;
    if let Some(addon) = state
        .ctx
        .addons
        .media_tracker_for(addon_id)
        && let Err(e) = addon
            .disconnect(&tracker.credentials, &tracker_ctx(&state.ctx))
            .await
    {
        warn!(user = %user.id, addon = %addon_id, error = %e, "tracker did not revoke credentials");
    }
    db::UserMediaTracker::delete(
        &state
            .ctx
            .db,
        tracker.id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        addons::trakt::TraktAddon,
        integration_test::{auth_header_with_token, authenticated_server, seed_movie},
    };
    use http::header::{AUTHORIZATION, HeaderValue};
    use httpmock::{
        Method::{GET, POST},
        MockServer,
    };
    use serde_json::json;

    fn auth(token: &str) -> (http::header::HeaderName, HeaderValue) {
        (
            AUTHORIZATION,
            HeaderValue::from_str(&auth_header_with_token(token)).unwrap(),
        )
    }

    async fn user_id(ctx: &AppContext) -> Uuid {
        db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap()
            .id
    }

    async fn trakt(ctx: &AppContext, server: &MockServer) -> Uuid {
        let addon = TraktAddon::new(
            "cid".into(),
            Some("secret".into()),
            &server.base_url(),
            &server.base_url(),
            remux_sdks::SharedRateLimit::new(),
        )
        .unwrap();
        crate::integration_test::register_media_tracker(ctx, "Trakt", Arc::new(addon))
            .await
            .id
    }

    /// Signs in with a pasted `token`; only `good` is accepted.
    struct TokenTracker;

    impl crate::addons::AddonKind for TokenTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait::async_trait]
    impl MediaTrackerAddon for TokenTracker {
        fn capabilities(
            &self,
        ) -> crate::addons::media_tracker::MediaTrackerCapabilities {
            crate::addons::media_tracker::MediaTrackerCapabilities {
                auth_flow: AuthFlow::Token,
                connect_fields: vec![remux_sdks::remux::AddonOption {
                    id: "token".into(),
                    name: "Token".into(),
                    description: None,
                    required: true,
                    default: None,
                    kind: remux_sdks::remux::AddonOptionType::Password,
                }],
                supported_events: vec![MediaTrackerEventKind::MarkPlayed],
                default_event_filter: vec![MediaTrackerEventKind::MarkPlayed],
                ..Default::default()
            }
        }

        async fn connect_with_token(
            &self,
            fields: &serde_json::Value,
            _ctx: &MediaTrackerCtx,
        ) -> crate::addons::media_tracker::MediaTrackerResult<MediaTrackerCredentials>
        {
            match fields["token"].as_str() {
                Some("good") => {
                    Ok(MediaTrackerCredentials::new(json!({ "token": "good" })))
                }
                Some("down") => Err(MediaTrackerError::retryable("503")),
                _ => Err(MediaTrackerError::reauth("invalid token")),
            }
        }

        async fn on_event(
            &self,
            _event: &crate::addons::media_tracker::MediaTrackerEvent,
            _target: &crate::addons::media_tracker::MediaTrackerTarget,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> crate::addons::media_tracker::MediaTrackerResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_token_connects_and_a_reconnect_keeps_the_filters() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let addon_id = crate::integration_test::register_media_tracker(
            ctx,
            "Tok",
            Arc::new(TokenTracker),
        )
        .await
        .id;
        let uid = user_id(ctx).await;
        let (h, v) = auth(&token);

        let list: Vec<TrackerConnection> = server
            .get(&format!("/remux/users/{uid}/trackers"))
            .add_header(h.clone(), v.clone())
            .await
            .json();
        assert_eq!(list[0].auth_flow, AuthFlow::Token);
        assert_eq!(list[0].connect_fields[0].id, "token");

        let resp = server
            .post(&format!("/remux/users/{uid}/trackers/{addon_id}/token"))
            .add_header(h.clone(), v.clone())
            .json(&json!({ "token": "good" }))
            .await;
        resp.assert_status_ok();
        let dto: TrackerConnection = resp.json();
        assert_eq!(dto.status, MediaTrackerStatus::Connected);
        assert_eq!(dto.event_filters, vec![MediaTrackerEventKind::MarkPlayed]);
        assert_eq!(dto.connect_fields[0].id, "token");

        server
            .put(&format!("/remux/users/{uid}/trackers/{addon_id}"))
            .add_header(h.clone(), v.clone())
            .json(&json!({ "eventFilters": [] }))
            .await
            .assert_status_ok();
        server
            .post(&format!("/remux/users/{uid}/trackers/{addon_id}/token"))
            .add_header(h, v)
            .json(&json!({ "token": "good" }))
            .await
            .assert_status_ok();
        let stored = UserMediaTracker::get_for_user_and_addon(&ctx.db, uid, addon_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            stored
                .event_filters
                .is_empty()
        );
        assert_eq!(
            stored
                .credentials
                .get_str("token"),
            Some("good")
        );
    }

    #[tokio::test]
    async fn a_rejected_token_stores_nothing() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let addon_id = crate::integration_test::register_media_tracker(
            ctx,
            "Tok",
            Arc::new(TokenTracker),
        )
        .await
        .id;
        let uid = user_id(ctx).await;
        let (h, v) = auth(&token);

        for (value, want) in [
            ("bad", StatusCode::BAD_REQUEST),
            ("down", StatusCode::BAD_GATEWAY),
        ] {
            server
                .post(&format!("/remux/users/{uid}/trackers/{addon_id}/token"))
                .add_header(h.clone(), v.clone())
                .json(&json!({ "token": value }))
                .expect_failure()
                .await
                .assert_status(want);
        }
        assert!(
            UserMediaTracker::get_for_user_and_addon(&ctx.db, uid, addon_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_device_code_tracker_does_not_take_a_token() {
        let (server, guard, token) = authenticated_server().await;
        let trakt_api = MockServer::start();
        let addon_id = trakt(&guard.0, &trakt_api).await;
        let uid = user_id(&guard.0).await;
        let (h, v) = auth(&token);

        server
            .post(&format!("/remux/users/{uid}/trackers/{addon_id}/token"))
            .add_header(h, v)
            .json(&json!({ "token": "good" }))
            .expect_failure()
            .await
            .assert_status_bad_request();
    }

    #[tokio::test]
    async fn an_unconnected_tracker_is_listed_as_disconnected() {
        let (server, guard, token) = authenticated_server().await;
        let trakt_api = MockServer::start();
        let addon_id = trakt(&guard.0, &trakt_api).await;
        let uid = user_id(&guard.0).await;
        let (h, v) = auth(&token);

        let resp = server
            .get(&format!("/remux/users/{uid}/trackers"))
            .add_header(h, v)
            .await;
        resp.assert_status_ok();
        let list: Vec<TrackerConnection> = resp.json();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].addon_id, addon_id);
        assert_eq!(list[0].name, "Trakt");
        assert_eq!(list[0].auth_flow, AuthFlow::OAuthDeviceCode);
        assert_eq!(list[0].status, MediaTrackerStatus::Disconnected);
    }

    #[tokio::test]
    async fn a_device_sign_in_connects_and_imports_history() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let movie = seed_movie(ctx).await;
        let trakt_api = MockServer::start();
        trakt_api.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/code");
            then.status(200)
                .json_body(json!({
                    "device_code": "dev", "user_code": "ABCD",
                    "verification_url": "https://trakt.tv/activate",
                    "expires_in": 600, "interval": 5
                }));
        });
        trakt_api.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token")
                .json_body_partial(r#"{"code":"dev"}"#);
            then.status(200)
                .json_body(json!({
                    "access_token": "at", "refresh_token": "rt",
                    "expires_in": 7_776_000,
                    "created_at": chrono::Utc::now().timestamp()
                }));
        });
        trakt_api.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/movies");
            then.status(200)
                .json_body(json!([{
                    "plays": 1, "last_watched_at": "2024-01-02T03:04:05.000Z",
                    "movie": {"title": "Heat", "year": 1995, "ids": {"imdb": "tt0113277", "tmdb": 949}}
                }]));
        });
        for path in ["/sync/watched/shows", "/sync/playback"] {
            trakt_api.mock(|when, then| {
                when.method(GET)
                    .path(path);
                then.status(200)
                    .json_body(json!([]));
            });
        }
        trakt_api.mock(|when, then| {
            when.method(GET)
                .path("/sync/last_activities");
            then.status(200)
                .json_body(
                    json!({ "movies": { "watched_at": "2024-01-02T03:04:05.000Z" } }),
                );
        });
        let addon_id = trakt(ctx, &trakt_api).await;
        let uid = user_id(ctx).await;
        let (h, v) = auth(&token);

        let resp = server
            .post(&format!("/remux/users/{uid}/trackers/{addon_id}/device"))
            .add_header(h.clone(), v.clone())
            .await;
        resp.assert_status_ok();
        let start: TrackerDeviceCode = resp.json();
        assert_eq!(start.user_code, "ABCD");
        assert_eq!(start.interval, 5);

        let resp = server
            .post(&format!(
                "/remux/users/{uid}/trackers/{addon_id}/device/poll"
            ))
            .add_header(h.clone(), v.clone())
            .json(&json!({ "pollToken": start.poll_token }))
            .await;
        resp.assert_status_ok();
        let poll: TrackerDevicePoll = resp.json();
        assert_eq!(poll.status, TrackerDevicePollStatus::Connected);
        assert_eq!(
            poll.connection
                .unwrap()
                .status,
            MediaTrackerStatus::Connected
        );

        // The import runs in the background.
        let user = db::User::get_by_id(&ctx.db, &uid)
            .await
            .unwrap()
            .unwrap();
        let mut played = false;
        for _ in 0..100 {
            played = db::UserMediaState::get_or_new(&ctx.db, &user, &movie)
                .await
                .unwrap()
                .play_count
                > 0;
            if played {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(played, "the imported movie should be marked played");
    }

    #[tokio::test]
    async fn a_slow_down_poll_answers_pending_at_once() {
        let (server, guard, token) = authenticated_server().await;
        let trakt_api = MockServer::start();
        let slow_down = trakt_api.mock(|when, then| {
            when.path("/oauth/device/token");
            then.status(429);
        });
        let addon_id = trakt(&guard.0, &trakt_api).await;
        let uid = user_id(&guard.0).await;
        let (h, v) = auth(&token);

        let started = std::time::Instant::now();
        let resp = server
            .post(&format!(
                "/remux/users/{uid}/trackers/{addon_id}/device/poll"
            ))
            .add_header(h, v)
            .json(&json!({ "pollToken": "dev" }))
            .await;

        resp.assert_status_ok();
        let poll: TrackerDevicePoll = resp.json();
        assert_eq!(poll.status, TrackerDevicePollStatus::Pending);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        slow_down.assert_hits(1);
    }

    #[tokio::test]
    async fn a_pending_or_declined_sign_in_stores_nothing() {
        let (server, guard, token) = authenticated_server().await;
        let trakt_api = MockServer::start();
        trakt_api.mock(|when, then| {
            when.path("/oauth/device/token")
                .json_body_partial(r#"{"code":"waiting"}"#);
            then.status(400);
        });
        trakt_api.mock(|when, then| {
            when.path("/oauth/device/token")
                .json_body_partial(r#"{"code":"declined"}"#);
            then.status(418);
        });
        let addon_id = trakt(&guard.0, &trakt_api).await;
        let uid = user_id(&guard.0).await;
        let (h, v) = auth(&token);

        for (code, want) in [
            ("waiting", TrackerDevicePollStatus::Pending),
            ("declined", TrackerDevicePollStatus::Denied),
        ] {
            let resp = server
                .post(&format!(
                    "/remux/users/{uid}/trackers/{addon_id}/device/poll"
                ))
                .add_header(h.clone(), v.clone())
                .json(&json!({ "pollToken": code }))
                .await;
            resp.assert_status_ok();
            let poll: TrackerDevicePoll = resp.json();
            assert_eq!(poll.status, want);
        }
        assert!(
            UserMediaTracker::get_for_user_and_addon(
                &guard
                    .0
                    .db,
                uid,
                addon_id
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn disconnect_revokes_and_removes_the_connection_even_if_revoke_fails() {
        let (server, guard, token) = authenticated_server().await;
        let trakt_api = MockServer::start();
        let revoke = trakt_api.mock(|when, then| {
            when.method(POST)
                .path("/oauth/revoke");
            then.status(503);
        });
        let addon_id = trakt(&guard.0, &trakt_api).await;
        let uid = user_id(&guard.0).await;
        let creds = crate::addons::media_tracker::MediaTrackerCredentials::new(json!({
            "access_token": "at", "refresh_token": "rt", "expires_at": 4_102_444_800_i64
        }));
        UserMediaTracker::new(uid, addon_id, creds, vec![])
            .upsert(
                &guard
                    .0
                    .db,
            )
            .await
            .unwrap();
        let (h, v) = auth(&token);

        let resp = server
            .delete(&format!("/remux/users/{uid}/trackers/{addon_id}"))
            .add_header(h.clone(), v.clone())
            .await;
        resp.assert_status(StatusCode::NO_CONTENT);
        // A provider outage is retried, then given up on.
        assert!(revoke.hits() >= 1);
        assert!(
            UserMediaTracker::get_for_user_and_addon(
                &guard
                    .0
                    .db,
                uid,
                addon_id
            )
            .await
            .unwrap()
            .is_none()
        );

        let resp = server
            .delete(&format!("/remux/users/{uid}/trackers/{addon_id}"))
            .add_header(h, v)
            .expect_failure()
            .await;
        resp.assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_user_cannot_manage_someone_elses_trackers() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let trakt_api = MockServer::start();
        let addon_id = trakt(ctx, &trakt_api).await;
        let (h, v) = auth(&token);
        server
            .post("/users/new")
            .add_header(h, v)
            .json(&json!({ "Name": "regular", "Password": "pw" }))
            .await;
        let resp = server
            .post("/users/authenticatebyname")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_static(crate::integration_test::AUTH_HEADER),
            )
            .json(&json!({ "Username": "regular", "Pw": "pw" }))
            .await;
        let other_token = resp.json::<serde_json::Value>()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();
        let admin = user_id(ctx).await;
        let (h, v) = auth(&other_token);

        let resp = server
            .delete(&format!("/remux/users/{admin}/trackers/{addon_id}"))
            .add_header(h, v)
            .expect_failure()
            .await;
        resp.assert_status(StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn pushing_can_be_turned_off_per_connection_and_survives_a_sign_in() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let trakt_api = MockServer::start();
        trakt_api.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token");
            then.status(200)
                .json_body(json!({
                    "access_token": "at2", "refresh_token": "rt2",
                    "expires_in": 7_776_000,
                    "created_at": chrono::Utc::now().timestamp()
                }));
        });
        let addon_id = trakt(ctx, &trakt_api).await;
        let uid = user_id(ctx).await;
        let (h, v) = auth(&token);
        let caps = ctx
            .addons
            .media_tracker_for(addon_id)
            .unwrap()
            .capabilities();
        UserMediaTracker::new(
            uid,
            addon_id,
            Default::default(),
            caps.default_event_filter
                .clone(),
        )
        .upsert(&ctx.db)
        .await
        .unwrap();

        let resp = server
            .get(&format!("/remux/users/{uid}/trackers"))
            .add_header(h.clone(), v.clone())
            .await;
        let list: Vec<TrackerConnection> = resp.json();
        assert!(
            list[0]
                .event_filters
                .contains(&MediaTrackerEventKind::PlaybackStart),
            "a new connection pushes"
        );

        let resp = server
            .put(&format!("/remux/users/{uid}/trackers/{addon_id}"))
            .add_header(h.clone(), v.clone())
            .json(&json!({ "eventFilters": ["rating"] }))
            .expect_failure()
            .await;
        resp.assert_status_bad_request();

        let resp = server
            .put(&format!("/remux/users/{uid}/trackers/{addon_id}"))
            .add_header(h.clone(), v.clone())
            .json(&json!({ "eventFilters": [] }))
            .await;
        resp.assert_status_ok();
        let dto: TrackerConnection = resp.json();
        assert!(
            dto.event_filters
                .is_empty()
        );

        // Signing in again (say after the token was revoked) keeps it off.
        server
            .post(&format!(
                "/remux/users/{uid}/trackers/{addon_id}/device/poll"
            ))
            .add_header(h, v)
            .json(&json!({ "pollToken": "dev" }))
            .await
            .assert_status_ok();
        let stored = UserMediaTracker::get_for_user_and_addon(&ctx.db, uid, addon_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            stored
                .event_filters
                .is_empty()
        );
        assert_eq!(
            stored
                .credentials
                .get_str("access_token"),
            Some("at2")
        );
    }

    #[tokio::test]
    async fn mirroring_unwatched_is_off_until_turned_on_and_leaves_pushing_alone() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let trakt_api = MockServer::start();
        let addon_id = trakt(ctx, &trakt_api).await;
        let uid = user_id(ctx).await;
        let (h, v) = auth(&token);
        let row = UserMediaTracker::new(
            uid,
            addon_id,
            Default::default(),
            vec![MediaTrackerEventKind::MarkPlayed],
        );
        row.upsert(&ctx.db)
            .await
            .unwrap();

        let list: Vec<TrackerConnection> = server
            .get(&format!("/remux/users/{uid}/trackers"))
            .add_header(h.clone(), v.clone())
            .await
            .json();
        assert!(!list[0].mirror_unwatched);

        let dto: TrackerConnection = server
            .put(&format!("/remux/users/{uid}/trackers/{addon_id}"))
            .add_header(h.clone(), v.clone())
            .json(&json!({ "mirrorUnwatched": true }))
            .await
            .json();
        assert!(dto.mirror_unwatched);
        assert_eq!(dto.event_filters, vec![MediaTrackerEventKind::MarkPlayed]);

        // Turning it off forgets what was imported.
        UserMediaTracker::set_imported_items(
            &ctx.db,
            row.id,
            &[crate::db::TrackedItem {
                item: "movie:1".into(),
                imdb: None,
                tmdb: Some(1),
                tvdb: None,
                season: None,
                episode: None,
            }],
        )
        .await
        .unwrap();
        server
            .put(&format!("/remux/users/{uid}/trackers/{addon_id}"))
            .add_header(h, v)
            .json(&json!({ "mirrorUnwatched": false }))
            .await
            .assert_status_ok();
        let stored = UserMediaTracker::get(&ctx.db, row.id)
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.mirror_unwatched);
        assert!(
            UserMediaTracker::imported_items(&ctx.db, row.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn the_deferred_push_is_off_until_turned_on_and_only_where_supported() {
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let trakt_api = MockServer::start();
        let addon_id = trakt(ctx, &trakt_api).await;
        let uid = user_id(ctx).await;
        let (h, v) = auth(&token);
        let row = UserMediaTracker::new(
            uid,
            addon_id,
            Default::default(),
            vec![MediaTrackerEventKind::MarkPlayed],
        );
        row.upsert(&ctx.db)
            .await
            .unwrap();
        let url = format!("/remux/users/{uid}/trackers/{addon_id}");

        let list: Vec<TrackerConnection> = server
            .get(&format!("/remux/users/{uid}/trackers"))
            .add_header(h.clone(), v.clone())
            .await
            .json();
        assert!(list[0].can_defer);
        assert_eq!(list[0].defer_minutes, 0);

        let dto: TrackerConnection = server
            .put(&url)
            .add_header(h.clone(), v.clone())
            .json(&json!({ "deferMinutes": 5 }))
            .await
            .json();
        assert_eq!(dto.defer_minutes, 5);
        assert_eq!(dto.event_filters, vec![MediaTrackerEventKind::MarkPlayed]);

        server
            .put(&url)
            .add_header(h.clone(), v.clone())
            .json(&json!({ "deferMinutes": 100000 }))
            .expect_failure()
            .await
            .assert_status_bad_request();

        let dto: TrackerConnection = server
            .put(&url)
            .add_header(h, v)
            .json(&json!({ "deferMinutes": 0 }))
            .await
            .json();
        assert_eq!(dto.defer_minutes, 0);
    }
}
