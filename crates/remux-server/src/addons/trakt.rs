//! Trakt as a media tracker: device-code sign-in, then an import of the user's
//! watched history and paused playbacks. Pushing activity back is a later step,
//! so no events are declared and the dispatcher never calls `on_event`.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use remux_sdks::{
    ClientError, RestClient,
    remux::{AddonOption, AddonOptionType},
    trakt::{self, TraktAuth},
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonPreset, AddonPresetRegistration,
    media_tracker::{
        AuthFlow, DeviceAuthPoll, DeviceAuthStart, MediaTrackerAddon,
        MediaTrackerCapabilities, MediaTrackerCredentials, MediaTrackerCtx,
        MediaTrackerError, MediaTrackerEvent, MediaTrackerResult, MediaTrackerTarget,
        RemoteWatch, SyncDirection,
    },
};
use crate::db;

const TICKS_PER_SECOND: i64 = 10_000_000;
/// Refresh this long before expiry, so a token never lapses mid-import.
const REFRESH_MARGIN_SECS: i64 = 60 * 60;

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
                    description: None,
                    required: true,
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
        let addon = Arc::new(TraktAddon::new(
            field("client_id")?,
            field("client_secret")?,
            trakt::API_URL,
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
    client_secret: String,
    /// `/sync` and `/users` reads: retried, and parked by the app's shared
    /// 429 cooldown.
    client: RestClient<TraktAuth>,
    /// `/oauth` calls: sent once, never parked (see `trakt_oauth_client`).
    oauth: RestClient<TraktAuth>,
}

impl TraktAddon {
    /// `rate_limit` is shared by every user of one Trakt app, since Trakt
    /// limits per app: a 429 for one user parks the others' calls too.
    pub fn new(
        client_id: String,
        client_secret: String,
        base_url: &str,
        rate_limit: remux_sdks::SharedRateLimit,
    ) -> Result<Self> {
        let client = trakt::trakt_client(&client_id, base_url)?
            .with_shared_rate_limit(rate_limit);
        let oauth = trakt::trakt_oauth_client(&client_id, base_url)?;
        Ok(Self {
            client_id,
            client_secret,
            client,
            oauth,
        })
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
            status: 403 | 423, ..
        } => MediaTrackerError::reauth("Trakt refused this account or app"),
        ClientError::Http { status, .. } => {
            MediaTrackerError::permanent(format!("Trakt returned {status}"))
        }
        ClientError::Transport(e) => MediaTrackerError::retryable(e.to_string()),
        other => MediaTrackerError::permanent(other.to_string()),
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

fn naive(at: Option<chrono::DateTime<chrono::Utc>>) -> Option<chrono::NaiveDateTime> {
    at.map(|t| t.naive_utc())
}

fn watched(
    ids: db::ExternalIds,
    season: Option<i64>,
    episode: Option<i64>,
    watched_at: Option<chrono::NaiveDateTime>,
) -> RemoteWatch {
    RemoteWatch {
        ids,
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
            ext_ids(
                &item
                    .movie
                    .as_ref()?
                    .ids,
            ),
            None,
            None,
        ),
        trakt::PlaybackKind::Episode => {
            let episode = item
                .episode
                .as_ref()?;
            (
                ext_ids(
                    &item
                        .show
                        .as_ref()?
                        .ids,
                ),
                Some(episode.season),
                Some(episode.number),
            )
        }
    };
    Some(RemoteWatch {
        ids,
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
            watch_state_sync: SyncDirection::Pull,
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
            Err(ClientError::Http { status, .. }) => {
                match trakt::DevicePollStatus::from_status(status) {
                    Some(
                        trakt::DevicePollStatus::Pending
                        | trakt::DevicePollStatus::SlowDown,
                    ) => Ok(DeviceAuthPoll::Pending),
                    Some(trakt::DevicePollStatus::Rejected) => {
                        Ok(DeviceAuthPoll::Denied)
                    }
                    None => Err(map_err(ClientError::Http {
                        status,
                        message: String::new(),
                        endpoint: None,
                        body: None,
                    })),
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
                ClientError::Http { status: 400, .. } => {
                    MediaTrackerError::reauth("Trakt refused the refresh token")
                }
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

    async fn on_event(
        &self,
        _event: &MediaTrackerEvent,
        _target: &MediaTrackerTarget,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        Err(MediaTrackerError::unsupported("scrobbling"))
    }

    /// Played movies and episodes, then paused playbacks. Played items come
    /// first so core can tell a rewatch in progress from a first watch.
    async fn import_history(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Vec<RemoteWatch>> {
        let access_token = TraktCredentials::parse(creds)?.access_token;
        let movies = self
            .client
            .execute(trakt::WatchedMoviesEndpoint {
                access_token: access_token.clone(),
            })
            .await
            .map_err(map_err)?;
        let shows = self
            .client
            .execute(trakt::WatchedShowsEndpoint {
                access_token: access_token.clone(),
            })
            .await
            .map_err(map_err)?;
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
                ext_ids(
                    &m.movie
                        .ids,
                ),
                None,
                None,
                naive(m.last_watched_at),
            ));
        }
        for show in &shows {
            let ids = ext_ids(
                &show
                    .show
                    .ids,
            );
            for season in &show.seasons {
                for ep in season
                    .episodes
                    .iter()
                    .filter(|e| e.plays > 0)
                {
                    out.push(watched(
                        ids.clone(),
                        Some(season.number),
                        Some(ep.number),
                        naive(ep.last_watched_at),
                    ));
                }
            }
        }
        out.extend(
            playback
                .iter()
                .filter_map(paused),
        );
        Ok(out)
    }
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
            "secret".into(),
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
    fn the_preset_needs_both_app_credentials() {
        let config = crate::Config::default();
        assert!(
            TraktPreset
                .from_cfg(Uuid::nil(), &json!({ "client_id": "cid" }), &config)
                .is_err()
        );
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
        // Nothing is pushed yet, so the dispatcher must never pick it.
        assert!(
            caps.supported_events
                .is_empty()
        );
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
                .header("authorization", "Bearer at");
            then.status(200)
                .json_body(json!([{
                    "plays": 1, "last_watched_at": "2024-01-01T10:00:00.000Z",
                    "movie": { "title": "Heat", "year": 1995, "ids": { "imdb": "tt0113277", "tmdb": 949 } }
                }]));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/shows");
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
                .path("/sync/playback");
            then.status(200)
                .json_body(json!([{
                    "progress": 50.0, "paused_at": "2024-02-03T00:00:00.000Z", "type": "episode",
                    "episode": { "season": 1, "number": 3, "runtime": 40, "ids": {} },
                    "show": { "title": "Breaking Bad", "ids": { "tvdb": 81189 } }
                }]));
        });

        let watches = addon(&server)
            .import_history(&creds(far_future()), &ctx())
            .await
            .unwrap();

        assert_eq!(watches.len(), 4);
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
}
