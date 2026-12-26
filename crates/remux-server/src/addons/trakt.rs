//! Trakt as a media tracker: device-code sign-in, an import of the user's
//! watched history and paused playbacks, and pushing playback and played
//! state back as scrobbles and history changes.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use remux_sdks::{
    ClientError, RestClient,
    remux::{AddonOption, AddonOptionType},
    trakt::{self, TraktAuth},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonPreset, AddonPresetRegistration,
    media_tracker::{
        AuthFlow, DeviceAuthPoll, DeviceAuthStart, MediaTrackerAddon,
        MediaTrackerCapabilities, MediaTrackerCredentials, MediaTrackerCtx,
        MediaTrackerError, MediaTrackerEvent, MediaTrackerEventKind,
        MediaTrackerResult, MediaTrackerTarget, RemoteHistory, RemoteWatch,
        SyncDirection,
    },
};
use crate::db;

const TICKS_PER_SECOND: i64 = 10_000_000;
/// Refresh this long before expiry, so a token never lapses mid-import.
const REFRESH_MARGIN_SECS: i64 = 60 * 60;
/// What Trakt pushes: playback as scrobbles, played state as history.
const PUSHED_EVENTS: [MediaTrackerEventKind; 5] = [
    MediaTrackerEventKind::PlaybackStart,
    MediaTrackerEventKind::PlaybackProgress,
    MediaTrackerEventKind::PlaybackStop,
    MediaTrackerEventKind::MarkPlayed,
    MediaTrackerEventKind::MarkUnplayed,
];
/// Trakt records a stop at or above this percentage as a play.
const SCROBBLE_WATCHED_PERCENT: f64 = 80.0;
/// Trakt clamps a larger `limit` on `/sync/history` and `/sync/watched` to this.
const HISTORY_PAGE_LIMIT: u32 = 250;
/// 25,000 items. Trakt allows a user 500 reads per 5 minutes, so even this
/// many pages stays well inside one window.
const MAX_HISTORY_PAGES: u32 = 100;

pub struct TraktPreset;

impl AddonPreset for TraktPreset {
    fn id(&self) -> &'static str {
        "trakt"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "trakt".to_string(),
            display_name: "Trakt".to_string(),
            description: "Lets each user connect their Trakt account and import \
                          their watched history and playback progress."
                .to_string(),
            icon: None,
            supported_resources: vec![],
            supported_types: vec![],
            supported_resources_user: vec![],
            supported_types_user: vec![],
            options: vec![
                AddonOption {
                    id: "client_id".to_string(),
                    name: "Client ID".to_string(),
                    description: Some(
                        "From a Trakt API app (trakt.tv/oauth/applications) with \
                         redirect URI urn:ietf:wg:oauth:2.0:oob."
                            .to_string(),
                    ),
                    required: true,
                    default: None,
                    kind: AddonOptionType::String,
                },
                AddonOption {
                    id: "client_secret".to_string(),
                    name: "Client secret".to_string(),
                    description: Some(
                        "Only if your Trakt app has one. Apps created since \
                         October 2026 don't, and work without it."
                            .to_string(),
                    ),
                    required: false,
                    default: None,
                    kind: AddonOptionType::Password,
                },
            ],
        }
    }

    fn from_cfg(
        &self,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let field = |key: &str| {
            cfg[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| anyhow!("trakt: {key} is required"))
        };
        let client_secret = cfg["client_secret"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let addon = Arc::new(TraktAddon::new(
            field("client_id")?,
            client_secret,
            trakt::API_URL,
            trakt::AUTH_URL,
            crate::common::addon_rate_limit(addon_id),
        )?);
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            media_tracker: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(TraktPreset))
}

/// What a connection stores. Expiry is kept absolute so `refresh` needs no
/// clock from when the token was issued.
#[derive(Clone, Serialize, Deserialize)]
struct TraktCredentials {
    access_token: String,
    refresh_token: String,
    /// Unix seconds.
    expires_at: i64,
}

impl TraktCredentials {
    fn parse(creds: &MediaTrackerCredentials) -> MediaTrackerResult<Self> {
        serde_json::from_value(
            creds
                .expose()
                .clone(),
        )
        .map_err(|_| {
            MediaTrackerError::reauth("stored Trakt credentials are unreadable")
        })
    }

    fn store(&self) -> MediaTrackerCredentials {
        remux_utils::Secret::new(serde_json::to_value(self).unwrap_or_default())
    }
}

impl From<trakt::TraktToken> for TraktCredentials {
    fn from(token: trakt::TraktToken) -> Self {
        Self {
            expires_at: token.expires_at(),
            access_token: token.access_token,
            refresh_token: token.refresh_token,
        }
    }
}

pub struct TraktAddon {
    client_id: String,
    /// `None` for apps Trakt issued without one (new apps since 2026-10).
    client_secret: Option<String>,
    /// `/sync` and `/users` reads: retried, and parked by the app's shared
    /// 429 cooldown.
    client: RestClient<TraktAuth>,
    /// `/oauth` calls: sent once, never parked (see `trakt_oauth_client`).
    oauth: RestClient<TraktAuth>,
}

impl TraktAddon {
    /// `rate_limit` is shared by every user of one Trakt app, since Trakt
    /// limits per app: a 429 for one user parks the others' calls too.
    /// `auth_url` serves the `/oauth` calls, `api_url` everything else.
    pub fn new(
        client_id: String,
        client_secret: Option<String>,
        api_url: &str,
        auth_url: &str,
        rate_limit: remux_sdks::SharedRateLimit,
    ) -> Result<Self> {
        let client = trakt::trakt_client(&client_id, api_url)?
            .with_shared_rate_limit(rate_limit);
        let oauth = trakt::trakt_oauth_client(&client_id, auth_url)?;
        Ok(Self {
            client_id,
            client_secret,
            client,
            oauth,
        })
    }

    async fn scrobble(
        &self,
        access_token: String,
        action: trakt::ScrobbleAction,
        item: serde_json::Value,
        progress: f64,
    ) -> MediaTrackerResult<()> {
        match self
            .client
            .execute(trakt::ScrobbleEndpoint {
                access_token,
                action,
                item,
                progress,
            })
            .await
        {
            // Trakt already has this scrobble, e.g. a retried request.
            Err(ClientError::Http { status: 409, .. }) => Ok(()),
            other => other
                .map(|_| ())
                .map_err(map_err),
        }
    }

    async fn history(
        &self,
        access_token: String,
        remove: bool,
        items: serde_json::Value,
    ) -> MediaTrackerResult<()> {
        self.client
            .execute(trakt::SyncHistoryEndpoint {
                access_token,
                remove,
                items,
            })
            .await
            .map_err(map_err)?;
        Ok(())
    }
}

/// The ids Trakt can look an item up by. Trakt matches on any one of them.
fn trakt_ids(ids: &db::ExternalIds) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(imdb) = &ids.imdb {
        out.insert("imdb".into(), serde_json::json!(imdb.to_string()));
    }
    if let Some(tmdb) = ids.tmdb {
        out.insert("tmdb".into(), serde_json::json!(tmdb));
    }
    if let Some(tvdb) = ids.tvdb {
        out.insert("tvdb".into(), serde_json::json!(tvdb));
    }
    serde_json::Value::Object(out)
}

fn has_trakt_ids(ids: &db::ExternalIds) -> bool {
    ids.imdb
        .is_some()
        || ids
            .tmdb
            .is_some()
        || ids
            .tvdb
            .is_some()
}

/// An episode keyed on its show plus season and episode numbers, which Trakt
/// resolves more reliably than episode ids.
fn show_episode(
    target: &MediaTrackerTarget,
) -> Option<(&MediaTrackerTarget, i64, i64)> {
    let series = target
        .series
        .as_deref()
        .filter(|s| has_trakt_ids(&s.ids))?;
    Some((series, target.season?, target.episode?))
}

fn unmatchable() -> MediaTrackerError {
    MediaTrackerError::permanent("item has no id Trakt can match")
}

/// The `movie`, or `show` plus `episode`, object a scrobble names.
fn scrobble_item(target: &MediaTrackerTarget) -> MediaTrackerResult<serde_json::Value> {
    match target.kind {
        db::MediaKind::Movie if has_trakt_ids(&target.ids) => {
            Ok(serde_json::json!({ "movie": { "ids": trakt_ids(&target.ids) } }))
        }
        db::MediaKind::Episode => {
            if let Some((series, season, number)) = show_episode(target) {
                Ok(serde_json::json!({
                    "show": { "ids": trakt_ids(&series.ids) },
                    "episode": { "season": season, "number": number },
                }))
            } else if has_trakt_ids(&target.ids) {
                Ok(serde_json::json!({ "episode": { "ids": trakt_ids(&target.ids) } }))
            } else {
                Err(unmatchable())
            }
        }
        _ => Err(MediaTrackerError::permanent(
            "Trakt scrobbles only movies and episodes",
        )),
    }
}

/// The `/sync/history` body naming one item. A show or season marks every
/// episode in it.
fn history_items(target: &MediaTrackerTarget) -> MediaTrackerResult<serde_json::Value> {
    let ids = || trakt_ids(&target.ids);
    match target.kind {
        db::MediaKind::Movie if has_trakt_ids(&target.ids) => {
            Ok(serde_json::json!({ "movies": [{ "ids": ids() }] }))
        }
        db::MediaKind::Series if has_trakt_ids(&target.ids) => {
            Ok(serde_json::json!({ "shows": [{ "ids": ids() }] }))
        }
        // A season cut out of a longer TMDB season is its released run of
        // episodes in that season on Trakt.
        db::MediaKind::Season if target.part_of_tmdb_season => {
            let (Some(series), Some(season)) = (
                target
                    .series
                    .as_deref()
                    .filter(|s| has_trakt_ids(&s.ids)),
                target.season,
            ) else {
                return Err(unmatchable());
            };
            let episodes: Vec<serde_json::Value> = target
                .episodes
                .iter()
                .filter(|&&(s, _)| s == season)
                .map(|&(_, number)| serde_json::json!({ "number": number }))
                .collect();
            if episodes.is_empty() {
                return Err(unmatchable());
            }
            Ok(serde_json::json!({ "shows": [{
                "ids": trakt_ids(&series.ids),
                "seasons": [{ "number": season, "episodes": episodes }],
            }] }))
        }
        db::MediaKind::Season if has_trakt_ids(&target.ids) => {
            Ok(serde_json::json!({ "seasons": [{ "ids": ids() }] }))
        }
        db::MediaKind::Episode => {
            if let Some((series, season, number)) = show_episode(target) {
                Ok(serde_json::json!({ "shows": [{
                    "ids": trakt_ids(&series.ids),
                    "seasons": [{ "number": season, "episodes": [{ "number": number }] }],
                }] }))
            } else if has_trakt_ids(&target.ids) {
                Ok(serde_json::json!({ "episodes": [{ "ids": ids() }] }))
            } else {
                Err(unmatchable())
            }
        }
        db::MediaKind::Movie | db::MediaKind::Series | db::MediaKind::Season => {
            Err(unmatchable())
        }
        _ => Err(MediaTrackerError::permanent(
            "Trakt tracks only movies and shows",
        )),
    }
}

/// How far into the item a position is, 0-100. Unknown without a runtime.
fn progress_percent(position_ticks: i64, target: &MediaTrackerTarget) -> f64 {
    match target
        .runtime_secs
        .filter(|r| *r > 0)
    {
        Some(runtime) => (position_ticks as f64 / TICKS_PER_SECOND as f64 * 100.0
            / runtime as f64)
            .clamp(0.0, 100.0),
        None => 0.0,
    }
}

/// The progress a stop reports, so Trakt records a play exactly when Remux
/// counted one: a finish always reads as watched and an abandon never does,
/// whatever Remux's own threshold is.
fn stop_progress(percent: f64, played: bool) -> f64 {
    if played {
        percent.max(100.0)
    } else {
        percent.min(SCROBBLE_WATCHED_PERCENT - 1.0)
    }
}

/// Trakt's statuses, sorted by what the caller should do about them.
fn map_err(err: ClientError) -> MediaTrackerError {
    match err {
        ClientError::Unauthorized => {
            MediaTrackerError::reauth("Trakt rejected the token")
        }
        ClientError::RateLimited { retry_after_secs } => {
            MediaTrackerError::retry_after(
                "Trakt rate limit",
                Duration::from_secs(retry_after_secs),
            )
        }
        ClientError::Http { status, .. } if status >= 500 => {
            MediaTrackerError::retryable(format!("Trakt returned {status}"))
        }
        // Trakt answers 403 for an unknown client id and 423 for a locked account.
        ClientError::Http {
            status: 403 | 423,
            body,
            ..
        } => MediaTrackerError::reauth(with_oauth_error(
            "Trakt refused this account or app".to_string(),
            body.as_ref(),
        )),
        ClientError::Http { status, body, .. } => MediaTrackerError::permanent(
            with_oauth_error(format!("Trakt returned {status}"), body.as_ref()),
        ),
        ClientError::Transport(e) => MediaTrackerError::retryable(e.to_string()),
        other => MediaTrackerError::permanent(other.to_string()),
    }
}

/// Appends the `error_description` (else `error`) of an OAuth error body,
/// such as `invalid_grant: session not found`, so the connection's last error
/// says what Trakt objected to. Other bodies are left out: they may echo
/// request data.
fn with_oauth_error(
    message: String,
    body: Option<&remux_utils::Secret<String>>,
) -> String {
    #[derive(Deserialize)]
    struct OAuthError {
        error: String,
        error_description: Option<String>,
    }
    let Some(err) =
        body.and_then(|b| serde_json::from_str::<OAuthError>(b.expose()).ok())
    else {
        return message;
    };
    match err.error_description {
        Some(desc) if !desc.is_empty() => format!("{message}: {}: {desc}", err.error),
        _ => format!("{message}: {}", err.error),
    }
}

fn ext_ids(ids: &trakt::TraktItemIds) -> db::ExternalIds {
    db::ExternalIds {
        imdb: ids
            .imdb
            .clone()
            .and_then(|s| db::NonEmptyString::try_new(s).ok()),
        tmdb: ids.tmdb,
        tvdb: ids.tvdb,
        ..Default::default()
    }
}

/// Trakt's own id, which stays put when an item's other ids change.
fn provider_id(ids: &trakt::TraktItemIds) -> Option<String> {
    ids.trakt
        .map(|id| id.to_string())
}

fn naive(at: Option<chrono::DateTime<chrono::Utc>>) -> Option<chrono::NaiveDateTime> {
    at.map(|t| t.naive_utc())
}

fn watched(
    ids: &trakt::TraktItemIds,
    season: Option<i64>,
    episode: Option<i64>,
    watched_at: Option<chrono::NaiveDateTime>,
) -> RemoteWatch {
    RemoteWatch {
        ids: ext_ids(ids),
        provider_id: provider_id(ids),
        season,
        episode,
        watched: true,
        position_ticks: None,
        watched_at,
        favorite: None,
        rating: None,
    }
}

/// Trakt stores a percentage. Without a runtime there is no position to give,
/// and 0% is not a resume point.
fn position_ticks(item: &trakt::PlaybackItem) -> Option<i64> {
    let minutes = item.runtime_minutes()?;
    if minutes <= 0 || item.progress <= 0.0 || item.progress >= 100.0 {
        return None;
    }
    Some((minutes as f64 * 60.0 * item.progress / 100.0) as i64 * TICKS_PER_SECOND)
}

fn paused(item: &trakt::PlaybackItem) -> Option<RemoteWatch> {
    let position_ticks = Some(position_ticks(item)?);
    let (ids, season, episode) = match item.kind {
        trakt::PlaybackKind::Movie => (
            &item
                .movie
                .as_ref()?
                .ids,
            None,
            None,
        ),
        trakt::PlaybackKind::Episode => {
            let episode = item
                .episode
                .as_ref()?;
            (
                &item
                    .show
                    .as_ref()?
                    .ids,
                Some(episode.season),
                Some(episode.number),
            )
        }
    };
    Some(RemoteWatch {
        ids: ext_ids(ids),
        provider_id: provider_id(ids),
        season,
        episode,
        watched: false,
        position_ticks,
        watched_at: naive(item.paused_at),
        favorite: None,
        rating: None,
    })
}

#[async_trait]
impl AddonKind for TraktAddon {
    fn id(&self) -> &'static str {
        "trakt"
    }
}

#[async_trait]
impl MediaTrackerAddon for TraktAddon {
    fn capabilities(&self) -> MediaTrackerCapabilities {
        MediaTrackerCapabilities {
            auth_flow: AuthFlow::OAuthDeviceCode,
            history_import: true,
            progress_import: true,
            watch_state_sync: SyncDirection::Both,
            supported_events: PUSHED_EVENTS.to_vec(),
            default_event_filter: PUSHED_EVENTS.to_vec(),
            ..Default::default()
        }
    }

    async fn begin_device_auth(
        &self,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<DeviceAuthStart> {
        let code = self
            .oauth
            .execute(trakt::DeviceCodeEndpoint {
                client_id: self
                    .client_id
                    .clone(),
            })
            .await
            .map_err(map_err)?;
        Ok(DeviceAuthStart {
            verification_url: code.verification_url,
            user_code: code.user_code,
            poll_token: code.device_code,
            interval: Duration::from_secs(code.interval),
            expires_in: Duration::from_secs(code.expires_in),
        })
    }

    async fn poll_device_auth(
        &self,
        poll_token: &str,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<DeviceAuthPoll> {
        let result = self
            .oauth
            .execute(trakt::DeviceTokenEndpoint {
                device_code: poll_token.to_string(),
                client_id: self
                    .client_id
                    .clone(),
                client_secret: self
                    .client_secret
                    .clone(),
            })
            .await;
        match result {
            Ok(token) => Ok(DeviceAuthPoll::Approved(
                TraktCredentials::from(token).store(),
            )),
            // Slowing down is the caller's job: it already polls at `interval`.
            Err(ClientError::RateLimited { .. }) => Ok(DeviceAuthPoll::Pending),
            Err(e @ ClientError::Http { status, .. }) => {
                match trakt::DevicePollStatus::from_status(status) {
                    Some(
                        trakt::DevicePollStatus::Pending
                        | trakt::DevicePollStatus::SlowDown,
                    ) => Ok(DeviceAuthPoll::Pending),
                    Some(trakt::DevicePollStatus::Rejected) => {
                        Ok(DeviceAuthPoll::Denied)
                    }
                    // Keeps Trakt's OAuth error, which says what is wrong
                    // with the app (an unknown client id, say).
                    None => Err(map_err(e)),
                }
            }
            Err(e) => Err(map_err(e)),
        }
    }

    async fn refresh(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<MediaTrackerCredentials> {
        let current = TraktCredentials::parse(creds)?;
        if current.expires_at - chrono::Utc::now().timestamp() > REFRESH_MARGIN_SECS {
            return Ok(creds.clone());
        }
        let token = self
            .oauth
            .execute(trakt::RefreshTokenEndpoint {
                refresh_token: current.refresh_token,
                client_id: self
                    .client_id
                    .clone(),
                client_secret: self
                    .client_secret
                    .clone(),
            })
            .await
            // A refresh token Trakt no longer accepts answers 400/401: only
            // signing in again fixes that.
            .map_err(|e| match e {
                ClientError::Http {
                    status: 400,
                    ref body,
                    ..
                } => MediaTrackerError::reauth(with_oauth_error(
                    "Trakt refused the refresh token".to_string(),
                    body.as_ref(),
                )),
                e => map_err(e),
            })?;
        Ok(TraktCredentials::from(token).store())
    }

    async fn verify(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        self.client
            .execute(trakt::UserSettingsEndpoint {
                access_token: TraktCredentials::parse(creds)?.access_token,
            })
            .await
            .map_err(map_err)?;
        Ok(())
    }

    async fn disconnect(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        self.oauth
            .execute(trakt::RevokeTokenEndpoint {
                access_token: TraktCredentials::parse(creds)?.access_token,
                client_id: self
                    .client_id
                    .clone(),
                client_secret: self
                    .client_secret
                    .clone(),
            })
            .await
            .map_err(map_err)?;
        Ok(())
    }

    /// Playback becomes scrobbles, played state becomes history. Imported
    /// plays never get here: an import writes state without emitting events.
    async fn on_event(
        &self,
        event: &MediaTrackerEvent,
        target: &MediaTrackerTarget,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        use trakt::ScrobbleAction::{Pause, Start, Stop};
        let access_token = TraktCredentials::parse(creds)?.access_token;
        match event {
            MediaTrackerEvent::PlaybackStart { position_ticks } => {
                let item = scrobble_item(target)?;
                self.scrobble(
                    access_token,
                    Start,
                    item,
                    progress_percent(*position_ticks, target),
                )
                .await
            }
            MediaTrackerEvent::PlaybackProgress {
                position_ticks,
                is_paused,
            } => {
                // Only pauses and resumes get here: a resume starts the
                // scrobble again, as Trakt expects.
                let action = if *is_paused { Pause } else { Start };
                self.scrobble(
                    access_token,
                    action,
                    scrobble_item(target)?,
                    progress_percent(*position_ticks, target),
                )
                .await
            }
            MediaTrackerEvent::PlaybackStop {
                position_ticks,
                played,
            } => {
                let item = scrobble_item(target)?;
                let progress =
                    stop_progress(progress_percent(*position_ticks, target), *played);
                self.scrobble(access_token, Stop, item, progress)
                    .await
            }
            // Trakt names a season by its own ids, or a cut one by its
            // episodes. One without either reaches trackers through its
            // series for providers that key on the show, and stays a no-op
            // here, as before.
            MediaTrackerEvent::MarkPlayed | MediaTrackerEvent::MarkUnplayed
                if target.kind == db::MediaKind::Season
                    && !target.part_of_tmdb_season
                    && !has_trakt_ids(&target.ids) =>
            {
                Ok(())
            }
            MediaTrackerEvent::MarkPlayed => {
                self.history(access_token, false, history_items(target)?)
                    .await
            }
            MediaTrackerEvent::MarkUnplayed => {
                self.history(access_token, true, history_items(target)?)
                    .await
            }
            other => Err(MediaTrackerError::unsupported(
                &other
                    .kind()
                    .to_string(),
            )),
        }
    }

    /// Only the play and pause times of movies and episodes: the parts of
    /// `last_activities` that `import_history` reads.
    async fn activity_marker(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Option<String>> {
        let activity = self
            .client
            .execute(trakt::LastActivitiesEndpoint {
                access_token: TraktCredentials::parse(creds)?.access_token,
            })
            .await
            .map_err(map_err)?;
        let stamp = |t: Option<chrono::DateTime<chrono::Utc>>| {
            t.map(|t| t.to_rfc3339())
                .unwrap_or_default()
        };
        Ok(Some(format!(
            "{}|{}|{}|{}",
            stamp(
                activity
                    .movies
                    .watched_at
            ),
            stamp(
                activity
                    .movies
                    .paused_at
            ),
            stamp(
                activity
                    .episodes
                    .watched_at
            ),
            stamp(
                activity
                    .episodes
                    .paused_at
            ),
        )))
    }

    /// Played movies and episodes, then paused playbacks. Played items come
    /// first so core can tell a rewatch in progress from a first watch.
    async fn import_history(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<RemoteHistory> {
        let access_token = TraktCredentials::parse(creds)?.access_token;
        let (movies, movies_complete) = paged("Trakt watched movies", |page| {
            self.client
                .execute(trakt::WatchedMoviesEndpoint {
                    access_token: access_token.clone(),
                    page,
                    limit: HISTORY_PAGE_LIMIT,
                })
        })
        .await?;
        let (shows, shows_complete) = paged("Trakt watched shows", |page| {
            self.client
                .execute(trakt::WatchedShowsEndpoint {
                    access_token: access_token.clone(),
                    page,
                    limit: HISTORY_PAGE_LIMIT,
                })
        })
        .await?;
        // Trakt documents `seasons` on every show, but for some accounts it
        // leaves the key out. Those shows' episodes come from the history.
        let seasonless: HashSet<i64> = shows
            .iter()
            .filter(|s| {
                s.seasons
                    .is_none()
            })
            .filter_map(|s| {
                s.show
                    .ids
                    .trakt
            })
            .collect();
        let (history, history_complete) = if seasonless.is_empty() {
            (Vec::new(), true)
        } else {
            paged("Trakt episode history", |page| {
                self.client
                    .execute(trakt::EpisodeHistoryEndpoint {
                        access_token: access_token.clone(),
                        page,
                        limit: HISTORY_PAGE_LIMIT,
                    })
            })
            .await?
        };
        let playback = self
            .client
            .execute(trakt::PlaybackEndpoint { access_token })
            .await
            .map_err(map_err)?;

        let mut out = Vec::new();
        for m in movies
            .iter()
            .filter(|m| m.plays > 0)
        {
            out.push(watched(
                &m.movie
                    .ids,
                None,
                None,
                naive(m.last_watched_at),
            ));
        }
        for show in &shows {
            let ids = &show
                .show
                .ids;
            for season in show
                .seasons
                .iter()
                .flatten()
            {
                for ep in season
                    .episodes
                    .iter()
                    .filter(|e| e.plays > 0)
                {
                    out.push(watched(
                        ids,
                        Some(season.number),
                        Some(ep.number),
                        naive(ep.last_watched_at),
                    ));
                }
            }
        }
        // One watch per episode, at its latest play.
        let mut played = BTreeMap::new();
        for h in &history {
            let Some(show) = h
                .show
                .ids
                .trakt
                .filter(|id| seasonless.contains(id))
            else {
                continue;
            };
            let key = (
                show,
                h.episode
                    .season,
                h.episode
                    .number,
            );
            played
                .entry(key)
                .and_modify(|(_, at)| {
                    if h.watched_at > *at {
                        *at = h.watched_at;
                    }
                })
                .or_insert((
                    &h.show
                        .ids,
                    h.watched_at,
                ));
        }
        for ((_, season, episode), (ids, at)) in played {
            out.push(watched(ids, Some(season), Some(episode), naive(at)));
        }
        out.extend(
            playback
                .iter()
                .filter_map(paused),
        );
        Ok(RemoteHistory {
            watches: out,
            complete: movies_complete && shows_complete && history_complete,
        })
    }
}

/// One Trakt list, page by page. A page shorter than the first one is the
/// last; the first one shows how many Trakt really puts on a page. A page
/// that repeats the previous one is also treated as the end: some Trakt
/// watched responses keep returning the last page instead of `[]`.
async fn paged<T, F, Fut>(
    what: &'static str,
    mut fetch: F,
) -> MediaTrackerResult<(Vec<T>, bool)>
where
    T: serde::Serialize,
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<T>, ClientError>>,
{
    let mut out = Vec::new();
    let mut page_size = None;
    let mut prev: Option<Vec<u8>> = None;
    for page in 1..=MAX_HISTORY_PAGES {
        let items = fetch(page)
            .await
            .map_err(map_err)?;
        let len = items.len();
        if len == 0 || len < *page_size.get_or_insert(len) {
            out.extend(items);
            return Ok((out, true));
        }
        let finger = serde_json::to_vec(&items).unwrap_or_default();
        if prev.as_ref() == Some(&finger) {
            return Ok((out, true));
        }
        prev = Some(finger);
        out.extend(items);
    }
    tracing::warn!(
        pages = MAX_HISTORY_PAGES,
        "{what} is longer than the import reads; older items were skipped"
    );
    Ok((out, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::{
        Method::{GET, POST},
        MockServer,
    };
    use serde_json::json;

    fn addon(server: &MockServer) -> TraktAddon {
        TraktAddon::new(
            "cid".into(),
            Some("secret".into()),
            &server.base_url(),
            &server.base_url(),
            remux_sdks::SharedRateLimit::new(),
        )
        .unwrap()
    }

    fn ctx() -> MediaTrackerCtx {
        MediaTrackerCtx {
            config: Arc::new(crate::Config::default()),
        }
    }

    fn creds(expires_at: i64) -> MediaTrackerCredentials {
        TraktCredentials {
            access_token: "at".into(),
            refresh_token: "rt".into(),
            expires_at,
        }
        .store()
    }

    fn far_future() -> i64 {
        chrono::Utc::now().timestamp() + 30 * 24 * 3600
    }

    #[test]
    fn the_preset_needs_a_client_id_and_takes_a_secret_only_if_there_is_one() {
        let config = crate::Config::default();
        for cfg in [json!({}), json!({ "client_id": "", "client_secret": "s" })] {
            assert!(
                TraktPreset
                    .from_cfg(Uuid::nil(), &cfg, &config)
                    .is_err(),
                "{cfg}"
            );
        }
        // Trakt stopped issuing secrets to new apps in October 2026.
        for cfg in [
            json!({ "client_id": "cid" }),
            json!({ "client_id": "cid", "client_secret": "" }),
        ] {
            assert!(
                TraktPreset
                    .from_cfg(Uuid::nil(), &cfg, &config)
                    .is_ok(),
                "{cfg}"
            );
        }
        let caps = TraktPreset
            .from_cfg(
                Uuid::nil(),
                &json!({ "client_id": "cid", "client_secret": "s" }),
                &config,
            )
            .unwrap();
        let tracker = caps
            .media_tracker
            .unwrap();
        let caps = tracker.capabilities();
        assert_eq!(caps.auth_flow, AuthFlow::OAuthDeviceCode);
        assert!(caps.history_import && caps.progress_import);
        assert_eq!(caps.watch_state_sync, SyncDirection::Both);
        // Push is on for a new connection.
        assert_eq!(caps.default_event_filter, caps.supported_events);
        assert!(caps.supports(MediaTrackerEventKind::PlaybackStop));
        assert!(!caps.supports(MediaTrackerEventKind::Rating));
    }

    #[tokio::test]
    async fn device_auth_hands_back_the_code_and_stores_the_approved_token() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/code");
            then.status(200)
                .json_body(json!({
                    "device_code": "dev", "user_code": "ABCD",
                    "verification_url": "https://trakt.tv/activate",
                    "expires_in": 600, "interval": 5
                }));
        });
        server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token")
                .json_body_partial(r#"{"code":"dev"}"#);
            then.status(200)
                .json_body(json!({
                    "access_token": "at", "refresh_token": "rt",
                    "expires_in": 86400, "created_at": 1_700_000_000
                }));
        });
        let addon = addon(&server);

        let start = addon
            .begin_device_auth(&ctx())
            .await
            .unwrap();
        assert_eq!(start.user_code, "ABCD");
        assert_eq!(start.interval, Duration::from_secs(5));

        let DeviceAuthPoll::Approved(stored) = addon
            .poll_device_auth(&start.poll_token, &ctx())
            .await
            .unwrap()
        else {
            panic!("expected approval");
        };
        let stored = TraktCredentials::parse(&stored).unwrap();
        assert_eq!(stored.access_token, "at");
        assert_eq!(stored.expires_at, 1_700_086_400);
    }

    #[tokio::test]
    async fn a_device_poll_waits_while_pending_and_stops_when_denied() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/oauth/device/token")
                .json_body_partial(r#"{"code":"waiting"}"#);
            then.status(400);
        });
        server.mock(|when, then| {
            when.path("/oauth/device/token")
                .json_body_partial(r#"{"code":"declined"}"#);
            then.status(418);
        });
        let addon = addon(&server);

        assert!(matches!(
            addon
                .poll_device_auth("waiting", &ctx())
                .await
                .unwrap(),
            DeviceAuthPoll::Pending
        ));
        assert!(matches!(
            addon
                .poll_device_auth("declined", &ctx())
                .await
                .unwrap(),
            DeviceAuthPoll::Denied
        ));
    }

    #[tokio::test]
    async fn an_app_without_a_secret_connects_without_sending_one() {
        let server = MockServer::start();
        // `json_body` matches the whole body: a `client_secret` key fails it.
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token")
                .json_body(json!({ "code": "dev", "client_id": "cid" }));
            then.status(200)
                .json_body(json!({
                    "access_token": "at", "token_type": "bearer",
                    "expires_in": 604800, "refresh_token": "rt",
                    "scope": "public", "created_at": 1_700_000_000
                }));
        });
        let addon = TraktAddon::new(
            "cid".into(),
            None,
            &server.base_url(),
            &server.base_url(),
            remux_sdks::SharedRateLimit::new(),
        )
        .unwrap();

        let poll = addon
            .poll_device_auth("dev", &ctx())
            .await
            .unwrap();

        mock.assert();
        assert!(matches!(poll, DeviceAuthPoll::Approved(_)));
    }

    #[tokio::test]
    async fn an_unexpected_poll_answer_keeps_trakts_reason() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/oauth/device/token");
            then.status(403)
                .json_body(json!({
                    "error": "invalid_client",
                    "error_description": "client not found"
                }));
        });

        let err = addon(&server)
            .poll_device_auth("dev", &ctx())
            .await
            .err()
            .unwrap();

        assert!(
            err.to_string()
                .contains("invalid_client: client not found"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_slow_down_poll_is_pending_at_once_and_sent_once() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.path("/oauth/device/token");
            then.status(429);
        });

        let started = std::time::Instant::now();
        let poll = addon(&server)
            .poll_device_auth("dev", &ctx())
            .await
            .unwrap();

        assert!(matches!(poll, DeviceAuthPoll::Pending));
        assert!(started.elapsed() < Duration::from_secs(5));
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn a_fresh_token_is_not_refreshed() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.path("/oauth/token");
            then.status(500);
        });
        let current = creds(far_future());

        let out = addon(&server)
            .refresh(&current, &ctx())
            .await
            .unwrap();

        assert_eq!(mock.hits(), 0);
        assert_eq!(out.expose(), current.expose());
    }

    #[tokio::test]
    async fn a_token_near_expiry_is_swapped_for_a_new_pair() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/token")
                .json_body_partial(
                    r#"{"refresh_token":"rt","grant_type":"refresh_token"}"#,
                );
            then.status(200)
                .json_body(json!({
                    "access_token": "at2", "refresh_token": "rt2",
                    "expires_in": 86400, "created_at": 1
                }));
        });

        let out = addon(&server)
            .refresh(&creds(0), &ctx())
            .await
            .unwrap();

        let out = TraktCredentials::parse(&out).unwrap();
        assert_eq!(out.access_token, "at2");
        assert_eq!(out.refresh_token, "rt2");
    }

    #[tokio::test]
    async fn a_refused_refresh_asks_the_user_to_reconnect() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/oauth/token");
            then.status(400);
        });

        let err = addon(&server)
            .refresh(&creds(0), &ctx())
            .await
            .unwrap_err();

        assert!(err.requires_reauth(), "{err}");
    }

    /// Trakt's answer for a refresh token issued before its sign-in moved to
    /// auth.trakt.tv: the user has to sign in once more.
    #[tokio::test]
    async fn a_refused_refresh_says_what_trakt_objected_to() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/oauth/token");
            then.status(400)
                .json_body(json!({
                    "error": "invalid_grant",
                    "error_description": "session not found"
                }));
        });

        let err = addon(&server)
            .refresh(&creds(0), &ctx())
            .await
            .unwrap_err();

        assert!(err.requires_reauth(), "{err}");
        assert!(
            err.to_string()
                .contains("invalid_grant: session not found"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn verify_flags_a_revoked_token_for_reconnect() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/users/settings");
            then.status(401);
        });

        let err = addon(&server)
            .verify(&creds(far_future()), &ctx())
            .await
            .unwrap_err();

        assert!(err.requires_reauth());
    }

    #[test]
    fn errors_split_into_retry_and_give_up() {
        assert!(
            map_err(ClientError::RateLimited {
                retry_after_secs: 5
            })
            .is_retryable()
        );
        let http = |status| ClientError::Http {
            status,
            message: String::new(),
            endpoint: None,
            body: None,
        };
        assert!(map_err(http(503)).is_retryable());
        assert!(map_err(http(423)).requires_reauth());
        let not_found = map_err(http(404));
        assert!(!not_found.is_retryable() && !not_found.requires_reauth());
    }

    #[test]
    fn progress_becomes_a_position_only_with_a_runtime() {
        let item = |progress: f64, runtime: Option<i64>| trakt::PlaybackItem {
            progress,
            paused_at: None,
            kind: trakt::PlaybackKind::Movie,
            movie: Some(trakt::TraktMovie {
                title: None,
                year: None,
                ids: Default::default(),
                runtime,
            }),
            episode: None,
            show: None,
        };
        // 25% of 120 minutes is 30 minutes.
        assert_eq!(
            position_ticks(&item(25.0, Some(120))),
            Some(30 * 60 * TICKS_PER_SECOND)
        );
        assert_eq!(position_ticks(&item(25.0, None)), None);
        assert_eq!(position_ticks(&item(0.0, Some(120))), None);
        assert_eq!(position_ticks(&item(100.0, Some(120))), None);
    }

    #[tokio::test]
    async fn import_reads_movies_episodes_and_paused_playbacks() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/movies")
                .query_param("page", "1")
                .query_param("limit", "250")
                .header("authorization", "Bearer at");
            then.status(200)
                .json_body(json!([{
                    "plays": 1, "last_watched_at": "2024-01-01T10:00:00.000Z",
                    "movie": { "title": "Heat", "year": 1995, "ids": { "imdb": "tt0113277", "tmdb": 949 } }
                }]));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/movies")
                .query_param("page", "2");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/shows")
                .query_param("page", "1")
                .query_param("limit", "250");
            then.status(200)
                .json_body(json!([{
                    "plays": 2, "last_watched_at": "2024-02-02T00:00:00.000Z",
                    "show": { "title": "Breaking Bad", "year": 2008, "ids": { "tvdb": 81189, "imdb": "tt0903747" } },
                    "seasons": [{ "number": 1, "episodes": [
                        { "number": 1, "plays": 1, "last_watched_at": "2024-02-01T00:00:00.000Z" },
                        { "number": 2, "plays": 1, "last_watched_at": "2024-02-02T00:00:00.000Z" }
                    ]}]
                }]));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/shows")
                .query_param("page", "2");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/playback");
            then.status(200)
                .json_body(json!([{
                    "progress": 50.0, "paused_at": "2024-02-03T00:00:00.000Z", "type": "episode",
                    "episode": { "season": 1, "number": 3, "runtime": 40, "ids": {} },
                    "show": { "title": "Breaking Bad", "ids": { "tvdb": 81189 } }
                }]));
        });

        let episode_history = server.mock(|when, then| {
            when.path("/sync/history/episodes");
            then.status(200)
                .json_body(json!([]));
        });

        let history = addon(&server)
            .import_history(&creds(far_future()), &ctx())
            .await
            .unwrap();
        assert!(history.complete);
        let watches = history.watches;

        episode_history.assert_hits(0);
        assert_eq!(watches.len(), 4);
        assert_eq!(
            watches[2]
                .provider_id
                .as_deref(),
            None,
            "no trakt id was sent"
        );
        let movie = &watches[0];
        assert!(
            movie.watched
                && movie
                    .season
                    .is_none()
        );
        assert_eq!(
            movie
                .ids
                .tmdb,
            Some(949)
        );
        assert_eq!(
            movie
                .watched_at
                .unwrap()
                .to_string(),
            "2024-01-01 10:00:00"
        );
        assert_eq!(
            (
                watches[2].season,
                watches[2].episode,
                watches[2]
                    .ids
                    .tvdb
            ),
            (Some(1), Some(2), Some(81189))
        );
        let paused = &watches[3];
        assert!(!paused.watched);
        assert_eq!(paused.episode, Some(3));
        assert_eq!(paused.position_ticks, Some(20 * 60 * TICKS_PER_SECOND));
    }

    /// The shape Trakt answers with for some accounts: shows without a
    /// `seasons` key, so the episodes have to come from the history.
    #[tokio::test]
    async fn import_reads_episodes_from_history_when_shows_have_no_seasons() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/sync/watched/movies");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.path("/sync/watched/shows")
                .query_param("page", "1")
                .query_param("limit", "250");
            then.status(200)
                .json_body(json!([
                    {
                        "plays": 3, "last_watched_at": "2024-02-03T00:00:00.000Z",
                        "last_updated_at": "2024-02-03T00:00:00.000Z", "reset_at": null,
                        "show": { "title": "Breaking Bad", "year": 2008, "ids": { "trakt": 1388, "tvdb": 81189 } }
                    },
                    {
                        "plays": 1, "last_watched_at": "2024-01-05T00:00:00.000Z",
                        "show": { "title": "Fargo", "year": 2014, "ids": { "trakt": 60203, "tvdb": 269613 } },
                        "seasons": [{ "number": 1, "episodes": [
                            { "number": 1, "plays": 1, "last_watched_at": "2024-01-05T00:00:00.000Z" }
                        ]}]
                    }
                ]));
        });
        server.mock(|when, then| {
            when.path("/sync/watched/shows")
                .query_param("page", "2");
            then.status(200)
                .json_body(json!([]));
        });
        let play = |id: i64, at: &str, show: (i64, i64), season: i64, number: i64| {
            json!({
                "id": id, "watched_at": at, "action": "scrobble", "type": "episode",
                "episode": { "season": season, "number": number, "title": null, "ids": {} },
                "show": { "title": null, "year": null, "ids": { "trakt": show.0, "tvdb": show.1 } }
            })
        };
        let bb = (1388, 81189);
        let fargo = (60203, 269613);
        let page1 = server.mock(|when, then| {
            when.path("/sync/history/episodes")
                .query_param("page", "1")
                .query_param("limit", "250");
            then.status(200)
                .json_body(json!([
                    play(5, "2024-02-03T00:00:00.000Z", bb, 1, 1),
                    play(4, "2024-02-02T00:00:00.000Z", bb, 1, 2)
                ]));
        });
        let page2 = server.mock(|when, then| {
            when.path("/sync/history/episodes")
                .query_param("page", "2");
            then.status(200)
                .json_body(json!([
                    // Already in Fargo's `seasons`.
                    play(3, "2024-01-05T00:00:00.000Z", fargo, 1, 1),
                    // An earlier play of a rewatched episode.
                    play(1, "2024-01-01T00:00:00.000Z", bb, 1, 1)
                ]));
        });
        let page3 = server.mock(|when, then| {
            when.path("/sync/history/episodes")
                .query_param("page", "3");
            then.status(200)
                .json_body(json!([]));
        });
        let page4 = server.mock(|when, then| {
            when.path("/sync/history/episodes")
                .query_param("page", "4");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.path("/sync/playback");
            then.status(200)
                .json_body(json!([]));
        });

        let history = addon(&server)
            .import_history(&creds(far_future()), &ctx())
            .await
            .unwrap();
        assert!(history.complete);
        let watches = history.watches;

        page1.assert();
        page2.assert();
        page3.assert();
        page4.assert_hits(0);
        let got: Vec<_> = watches
            .iter()
            .map(|w| {
                (
                    w.ids
                        .tvdb,
                    w.season,
                    w.episode,
                    w.watched,
                    w.watched_at
                        .map(|t| t.to_string()),
                )
            })
            .collect();
        let at = |s: &str| Some(s.to_string());
        assert_eq!(
            got,
            vec![
                // From `seasons`, as before.
                (
                    Some(269613),
                    Some(1),
                    Some(1),
                    true,
                    at("2024-01-05 00:00:00")
                ),
                // From the history: one watch per episode, at its latest play.
                (
                    Some(81189),
                    Some(1),
                    Some(1),
                    true,
                    at("2024-02-03 00:00:00")
                ),
                (
                    Some(81189),
                    Some(1),
                    Some(2),
                    true,
                    at("2024-02-02 00:00:00")
                ),
            ]
        );
    }

    /// A history longer than the import reads is reported as cut short, so
    /// core never reads the plays past the cap as un-watched.
    #[tokio::test]
    async fn an_episode_history_past_the_page_cap_is_reported_incomplete() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/sync/watched/movies");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.path("/sync/watched/shows")
                .query_param("page", "1")
                .query_param("limit", "250");
            then.status(200)
                .json_body(json!([{
                    "plays": 1, "last_watched_at": "2024-02-03T00:00:00.000Z",
                    "show": { "title": "Breaking Bad", "year": 2008, "ids": { "trakt": 1388, "tvdb": 81189 } }
                }]));
        });
        server.mock(|when, then| {
            when.path("/sync/watched/shows")
                .query_param("page", "2");
            then.status(200)
                .json_body(json!([]));
        });
        // Every page is full and different, so the history never ends within
        // the cap.
        let pages: Vec<_> = (1..=MAX_HISTORY_PAGES)
            .map(|page| {
                server.mock(|when, then| {
                    when.path("/sync/history/episodes")
                        .query_param("page", page.to_string());
                    then.status(200)
                        .json_body(json!([{
                            "id": page, "watched_at": "2024-02-03T00:00:00.000Z", "action": "scrobble", "type": "episode",
                            "episode": { "season": 1, "number": page, "title": null, "ids": {} },
                            "show": { "title": null, "year": null, "ids": { "trakt": 1388, "tvdb": 81189 } }
                        }]));
                })
            })
            .collect();
        server.mock(|when, then| {
            when.path("/sync/playback");
            then.status(200)
                .json_body(json!([]));
        });

        let history = addon(&server)
            .import_history(&creds(far_future()), &ctx())
            .await
            .unwrap();

        for page in &pages {
            page.assert();
        }
        assert!(!history.complete);
        assert_eq!(
            history.watches[0]
                .provider_id
                .as_deref(),
            Some("1388")
        );
    }

    #[tokio::test]
    async fn import_reads_every_page_of_watched_movies() {
        let server = MockServer::start();
        let movie = |tmdb: i64| {
            json!({
                "plays": 1, "last_watched_at": "2024-01-01T00:00:00.000Z",
                "movie": { "title": "M", "year": 2000, "ids": { "tmdb": tmdb } }
            })
        };
        let page1 = server.mock(|when, then| {
            when.path("/sync/watched/movies")
                .query_param("page", "1")
                .query_param("limit", "250");
            then.status(200)
                .json_body(json!([movie(1), movie(2)]));
        });
        let page2 = server.mock(|when, then| {
            when.path("/sync/watched/movies")
                .query_param("page", "2");
            then.status(200)
                .json_body(json!([movie(3)]));
        });
        let page3 = server.mock(|when, then| {
            when.path("/sync/watched/movies")
                .query_param("page", "3");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.path("/sync/watched/shows");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.path("/sync/playback");
            then.status(200)
                .json_body(json!([]));
        });

        let history = addon(&server)
            .import_history(&creds(far_future()), &ctx())
            .await
            .unwrap();

        page1.assert();
        page2.assert();
        page3.assert_hits(0);
        assert!(history.complete);
        let got: Vec<_> = history
            .watches
            .iter()
            .map(|w| {
                w.ids
                    .tmdb
            })
            .collect();
        assert_eq!(got, vec![Some(1), Some(2), Some(3)]);
    }

    #[tokio::test]
    async fn import_stops_when_a_watched_page_repeats() {
        let server = MockServer::start();
        let movie = |tmdb: i64| {
            json!({
                "plays": 1, "last_watched_at": "2024-01-01T00:00:00.000Z",
                "movie": { "title": "M", "year": 2000, "ids": { "tmdb": tmdb } }
            })
        };
        // Full pages that never shrink: without a repeat check this would
        // run to MAX_HISTORY_PAGES.
        let pages = server.mock(|when, then| {
            when.path("/sync/watched/movies");
            then.status(200)
                .json_body(json!([movie(1), movie(2)]));
        });
        server.mock(|when, then| {
            when.path("/sync/watched/shows");
            then.status(200)
                .json_body(json!([]));
        });
        server.mock(|when, then| {
            when.path("/sync/playback");
            then.status(200)
                .json_body(json!([]));
        });

        let history = addon(&server)
            .import_history(&creds(far_future()), &ctx())
            .await
            .unwrap();

        // Page 1 stored, page 2 matches page 1, stop. No further pages.
        pages.assert_hits(2);
        assert!(history.complete);
        assert_eq!(
            history
                .watches
                .len(),
            2
        );
    }

    fn movie(runtime_secs: Option<i64>) -> MediaTrackerTarget {
        MediaTrackerTarget {
            kind: db::MediaKind::Movie,
            title: "Heat".into(),
            year: Some(1995),
            ids: db::ExternalIds {
                tmdb: Some(949),
                ..Default::default()
            },
            series: None,
            season: None,
            episode: None,
            episodes: Vec::new(),
            part_of_tmdb_season: false,
            runtime_secs,
        }
    }

    fn episode() -> MediaTrackerTarget {
        MediaTrackerTarget {
            kind: db::MediaKind::Episode,
            title: "Pilot".into(),
            year: None,
            ids: db::ExternalIds::default(),
            series: Some(Box::new(MediaTrackerTarget {
                kind: db::MediaKind::Series,
                title: "Breaking Bad".into(),
                ids: db::ExternalIds {
                    tvdb: Some(81189),
                    ..Default::default()
                },
                ..movie(None)
            })),
            season: Some(1),
            episode: Some(3),
            episodes: Vec::new(),
            part_of_tmdb_season: false,
            runtime_secs: Some(3000),
        }
    }

    const MINUTE: i64 = 60 * TICKS_PER_SECOND;

    /// Pause and resume each arrive once, from the session: a pause is
    /// scrobble/pause, a resume starts the scrobble again, and a second pause
    /// after a resume is sent too.
    #[tokio::test]
    async fn pause_resume_and_pause_again_scrobble_pause_start_pause() {
        let server = MockServer::start();
        let item = json!({ "movie": { "ids": { "tmdb": 949 } } });
        let scrobble = |action: &str, progress: f64| {
            let mut body = item.clone();
            body["progress"] = json!(progress);
            server.mock(|when, then| {
                when.method(POST)
                    .path(format!("/scrobble/{action}"))
                    .header("authorization", "Bearer at")
                    .json_body(body);
                then.status(201)
                    .json_body(json!({}));
            })
        };
        let start = scrobble("start", 0.0);
        let pause = scrobble("pause", 25.0);
        let resume = scrobble("start", 25.0);
        let pause_again = scrobble("pause", 50.0);
        let stop = scrobble("stop", 100.0);
        let trakt = addon(&server);
        let target = movie(Some(100 * 60));
        let creds = creds(far_future());
        let send = |event: MediaTrackerEvent| {
            let trakt = &trakt;
            let target = &target;
            let creds = &creds;
            async move {
                trakt
                    .on_event(&event, target, creds, &ctx())
                    .await
                    .unwrap()
            }
        };
        let progress =
            |minutes: i64, is_paused: bool| MediaTrackerEvent::PlaybackProgress {
                position_ticks: minutes * MINUTE,
                is_paused,
            };

        send(MediaTrackerEvent::PlaybackStart { position_ticks: 0 }).await;
        send(progress(25, true)).await;
        send(progress(25, false)).await;
        send(progress(50, true)).await;
        // Remux counted it played below Trakt's own 80%: Trakt still gets a play.
        send(MediaTrackerEvent::PlaybackStop {
            position_ticks: 75 * MINUTE,
            played: true,
        })
        .await;

        start.assert_hits(1);
        pause.assert_hits(1);
        resume.assert_hits(1);
        pause_again.assert_hits(1);
        stop.assert_hits(1);
    }

    #[test]
    fn a_stop_reads_as_watched_exactly_when_remux_counted_a_play() {
        assert_eq!(stop_progress(75.0, true), 100.0);
        assert!(stop_progress(95.0, false) < SCROBBLE_WATCHED_PERCENT);
        assert_eq!(stop_progress(30.0, false), 30.0);
        assert_eq!(progress_percent(30 * MINUTE, &movie(None)), 0.0);
        assert_eq!(progress_percent(30 * MINUTE, &movie(Some(60 * 60))), 50.0);
    }

    #[tokio::test]
    async fn an_episode_scrobbles_by_its_show_and_a_repeat_is_not_an_error() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/scrobble/start")
                .json_body(json!({
                    "show": { "ids": { "tvdb": 81189 } },
                    "episode": { "season": 1, "number": 3 },
                    "progress": 10.0
                }));
            then.status(409)
                .json_body(json!({ "watched_at": "2024-01-01T00:00:00.000Z" }));
        });

        addon(&server)
            .on_event(
                &MediaTrackerEvent::PlaybackStart {
                    position_ticks: 5 * MINUTE,
                },
                &episode(),
                &creds(far_future()),
                &ctx(),
            )
            .await
            .unwrap();

        mock.assert();
    }

    #[tokio::test]
    async fn marking_played_and_unplayed_adds_and_removes_history() {
        let server = MockServer::start();
        let add = server.mock(|when, then| {
            when.method(POST)
                .path("/sync/history")
                .json_body(json!({ "shows": [{
                    "ids": { "tvdb": 81189 },
                    "seasons": [{ "number": 1, "episodes": [{ "number": 3 }] }]
                }] }));
            then.status(201)
                .json_body(json!({}));
        });
        let remove = server.mock(|when, then| {
            when.method(POST)
                .path("/sync/history/remove")
                .json_body(json!({ "movies": [{ "ids": { "tmdb": 949 } }] }));
            then.status(200)
                .json_body(json!({}));
        });
        let trakt = addon(&server);
        let creds = creds(far_future());

        trakt
            .on_event(&MediaTrackerEvent::MarkPlayed, &episode(), &creds, &ctx())
            .await
            .unwrap();
        trakt
            .on_event(
                &MediaTrackerEvent::MarkUnplayed,
                &movie(None),
                &creds,
                &ctx(),
            )
            .await
            .unwrap();

        add.assert();
        remove.assert();
    }

    #[tokio::test]
    async fn an_item_without_trakt_ids_is_refused_without_a_call() {
        let server = MockServer::start();
        let any = server.mock(|when, then| {
            when.any_request();
            then.status(201);
        });
        let target = MediaTrackerTarget {
            ids: db::ExternalIds::default(),
            ..movie(None)
        };

        let err = addon(&server)
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &target,
                &creds(far_future()),
                &ctx(),
            )
            .await
            .unwrap_err();

        assert!(!err.is_retryable());
        any.assert_hits(0);
    }

    #[tokio::test]
    async fn a_season_without_ids_of_its_own_is_skipped_quietly() {
        let server = MockServer::start();
        let any = server.mock(|when, then| {
            when.any_request();
            then.status(201);
        });
        let season = MediaTrackerTarget {
            kind: db::MediaKind::Season,
            ids: db::ExternalIds::default(),
            season: Some(1),
            episode: Some(10),
            ..episode()
        };

        addon(&server)
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &season,
                &creds(far_future()),
                &ctx(),
            )
            .await
            .unwrap();

        any.assert_hits(0);
    }

    /// A season cut out of a longer TMDB season (Jujutsu Kaisen's third,
    /// TMDB's S1E48-59) has no ids of its own: it is marked as its released
    /// run of episodes in TMDB's season, here 5 of its 12.
    #[test]
    fn a_cut_season_is_sent_as_its_released_episodes() {
        let season = MediaTrackerTarget {
            kind: db::MediaKind::Season,
            ids: db::ExternalIds::default(),
            season: Some(1),
            episode: Some(52),
            episodes: (48..=52)
                .map(|e| (1, e))
                .collect(),
            part_of_tmdb_season: true,
            ..episode()
        };

        let body = history_items(&season).unwrap();

        let episodes = &body["shows"][0]["seasons"][0]["episodes"];
        assert_eq!(body["shows"][0]["ids"]["tvdb"], 81189);
        assert_eq!(body["shows"][0]["seasons"][0]["number"], 1);
        assert_eq!(
            episodes
                .as_array()
                .map(Vec::len),
            Some(5)
        );
        assert_eq!(
            (&episodes[0]["number"], &episodes[4]["number"]),
            (&json!(48), &json!(52))
        );
    }

    #[tokio::test]
    async fn the_activity_marker_moves_only_with_plays_and_pauses() {
        let server = MockServer::start();
        let mut mock = server.mock(|when, then| {
            when.method(GET)
                .path("/sync/last_activities");
            then.status(200)
                .json_body(json!({
                    "all": "2024-03-01T00:00:00.000Z",
                    "movies": { "watched_at": "2024-02-01T00:00:00.000Z", "rated_at": "2024-03-01T00:00:00.000Z" },
                    "episodes": { "paused_at": "2024-02-02T00:00:00.000Z" }
                }));
        });
        let trakt = addon(&server);
        let creds = creds(far_future());
        let first = trakt
            .activity_marker(&creds, &ctx())
            .await
            .unwrap()
            .unwrap();
        mock.delete();

        // A new rating moves `all` but changes nothing an import reads.
        mock = server.mock(|when, then| {
            when.method(GET)
                .path("/sync/last_activities");
            then.status(200)
                .json_body(json!({
                    "all": "2024-04-01T00:00:00.000Z",
                    "movies": { "watched_at": "2024-02-01T00:00:00.000Z", "rated_at": "2024-04-01T00:00:00.000Z" },
                    "episodes": { "paused_at": "2024-02-02T00:00:00.000Z" }
                }));
        });
        let rated = trakt
            .activity_marker(&creds, &ctx())
            .await
            .unwrap()
            .unwrap();
        mock.delete();

        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/last_activities");
            then.status(200)
                .json_body(json!({
                    "movies": { "watched_at": "2024-02-01T00:00:00.000Z" },
                    "episodes": { "paused_at": "2024-04-02T00:00:00.000Z" }
                }));
        });
        let paused = trakt
            .activity_marker(&creds, &ctx())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(first, rated);
        assert_ne!(first, paused);
    }
}
