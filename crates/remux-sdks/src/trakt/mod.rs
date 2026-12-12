use crate::{Auth, Body, Endpoint, RestClient};
use chrono::{DateTime, Utc};
use http::{HeaderMap, HeaderValue, Method, header};
use serde::{Deserialize, Serialize};

pub const API_URL: &str = "https://api.trakt.tv";
/// Host for every `/oauth` call. Trakt moved sign-in off the API host and
/// stops serving it there from 2027-02-01.
pub const AUTH_URL: &str = "https://auth.trakt.tv";

/// Trakt's out-of-band redirect, which the device-code flow's refresh requires.
const OOB_REDIRECT_URI: &str = "urn:ietf:wg:oauth:2.0:oob";

#[derive(Clone, Debug)]
pub struct TraktAuth {
    pub client_id: String,
}

impl Auth for TraktAuth {
    // No Content-Type here: `Body::Json` sets it, and a second copy on a POST
    // is not something to rely on a server tolerating.
    fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("trakt-api-key", &self.client_id)
            .header("trakt-api-version", "2")
            .header("Accept", "application/json")
            .header("User-Agent", "Mozilla/5.0 (compatible; remux/1.0)")
    }
}

/// The user's OAuth access token, sent on every `/sync` and `/users` call.
fn bearer(access_token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {access_token}")) {
        headers.insert(header::AUTHORIZATION, value);
    }
    headers
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TraktItemIds {
    pub trakt: Option<i64>,
    pub slug: Option<String>,
    pub imdb: Option<String>,
    pub tmdb: Option<i64>,
    pub tvdb: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraktPopularItem {
    pub ids: TraktItemIds,
}

#[derive(Debug, Clone, Serialize)]
pub struct PopularParams {
    pub limit: u32,
}

#[derive(Debug, Clone)]
pub struct MoviePopularEndpoint {
    pub limit: u32,
}

impl Endpoint for MoviePopularEndpoint {
    type Output = Vec<TraktPopularItem>;

    fn path(&self) -> String {
        "movies/popular".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        PopularParams { limit: self.limit }
    }
}

#[derive(Debug, Clone)]
pub struct ShowPopularEndpoint {
    pub limit: u32,
}

impl Endpoint for ShowPopularEndpoint {
    type Output = Vec<TraktPopularItem>;

    fn path(&self) -> String {
        "shows/popular".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        PopularParams { limit: self.limit }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraktStats {
    pub watchers: u64,
    pub recommended: u64,
    pub favorited: u64,
}

impl TraktStats {
    pub fn raw_score(&self) -> f64 {
        self.watchers as f64
            + self.recommended as f64 * 20.0
            + self.favorited as f64 * 10.0
    }
}

#[derive(Debug, Clone)]
pub struct MovieStatsEndpoint {
    pub imdb_id: String,
}

impl Endpoint for MovieStatsEndpoint {
    type Output = TraktStats;

    fn path(&self) -> String {
        format!("movies/{}/stats", self.imdb_id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        ()
    }
}

#[derive(Debug, Clone)]
pub struct ShowStatsEndpoint {
    pub imdb_id: String,
}

impl Endpoint for ShowStatsEndpoint {
    type Output = TraktStats;

    fn path(&self) -> String {
        format!("shows/{}/stats", self.imdb_id)
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        ()
    }
}

// ---------------------------------------------------------------------------
// OAuth device-code flow
// ---------------------------------------------------------------------------

/// `POST /oauth/device/code`: what the user is shown, plus the code to poll with.
#[derive(Clone, Deserialize, Serialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    /// Seconds until `device_code` stops working.
    pub expires_in: u64,
    /// Seconds Trakt wants between polls.
    pub interval: u64,
}

#[derive(Clone)]
pub struct DeviceCodeEndpoint {
    pub client_id: String,
}

impl Endpoint for DeviceCodeEndpoint {
    type Output = DeviceCode;

    fn path(&self) -> String {
        "oauth/device/code".to_string()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(serde_json::json!({ "client_id": self.client_id }))
    }
}

/// An access/refresh token pair, from a device approval or a refresh.
#[derive(Clone, Deserialize, Serialize)]
pub struct TraktToken {
    pub access_token: String,
    pub refresh_token: String,
    /// Seconds from `created_at`.
    pub expires_in: i64,
    /// Unix seconds.
    pub created_at: i64,
}

impl TraktToken {
    pub fn expires_at(&self) -> i64 {
        self.created_at + self.expires_in
    }
}

/// `POST /oauth/device/token`. Until the user approves, Trakt answers with a
/// status instead of a token; see [`DevicePollStatus`].
#[derive(Clone)]
pub struct DeviceTokenEndpoint {
    pub device_code: String,
    pub client_id: String,
    /// `None` for apps Trakt issued without a secret. Trakt has deprecated
    /// the secret for user sign-in and treats it as optional.
    pub client_secret: Option<String>,
}

impl Endpoint for DeviceTokenEndpoint {
    type Output = TraktToken;

    fn path(&self) -> String {
        "oauth/device/token".to_string()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(with_secret(
            serde_json::json!({
                "code": self.device_code,
                "client_id": self.client_id,
            }),
            self.client_secret
                .as_deref(),
        ))
    }
}

/// Adds `client_secret` to an `/oauth` body only when the app has one: Trakt
/// no longer issues a secret to new apps, so the key is left out rather than
/// sent blank.
fn with_secret(mut body: serde_json::Value, secret: Option<&str>) -> serde_json::Value {
    if let (Some(secret), Some(map)) = (secret, body.as_object_mut()) {
        map.insert("client_secret".into(), secret.into());
    }
    body
}

/// What a non-200 answer to [`DeviceTokenEndpoint`] means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevicePollStatus {
    /// 400: not approved yet, keep polling.
    Pending,
    /// 429: polling faster than `interval`.
    SlowDown,
    /// 404 invalid code, 409 already used, 410 expired, 418 denied.
    Rejected,
}

impl DevicePollStatus {
    pub fn from_status(status: u16) -> Option<Self> {
        match status {
            400 => Some(Self::Pending),
            429 => Some(Self::SlowDown),
            404 | 409 | 410 | 418 => Some(Self::Rejected),
            _ => None,
        }
    }
}

/// `POST /oauth/token` with `grant_type=refresh_token`.
#[derive(Clone)]
pub struct RefreshTokenEndpoint {
    pub refresh_token: String,
    pub client_id: String,
    /// `None` for apps Trakt issued without a secret. Trakt has deprecated
    /// the secret for user sign-in and treats it as optional.
    pub client_secret: Option<String>,
}

impl Endpoint for RefreshTokenEndpoint {
    type Output = TraktToken;

    fn path(&self) -> String {
        "oauth/token".to_string()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(with_secret(
            serde_json::json!({
                "refresh_token": self.refresh_token,
                "client_id": self.client_id,
                "redirect_uri": OOB_REDIRECT_URI,
                "grant_type": "refresh_token",
            }),
            self.client_secret
                .as_deref(),
        ))
    }
}

/// `POST /oauth/revoke`.
#[derive(Clone)]
pub struct RevokeTokenEndpoint {
    pub access_token: String,
    pub client_id: String,
    /// `None` for apps Trakt issued without a secret. Trakt has deprecated
    /// the secret for user sign-in and treats it as optional.
    pub client_secret: Option<String>,
}

impl Endpoint for RevokeTokenEndpoint {
    type Output = serde_json::Value;

    fn path(&self) -> String {
        "oauth/revoke".to_string()
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn body(&self) -> Body {
        Body::Json(with_secret(
            serde_json::json!({
                "token": self.access_token,
                "client_id": self.client_id,
            }),
            self.client_secret
                .as_deref(),
        ))
    }
}

// ---------------------------------------------------------------------------
// The user's own data
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraktUser {
    pub username: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraktUserSettings {
    pub user: TraktUser,
}

/// `GET /users/settings`: the cheapest call that proves a token works.
#[derive(Clone)]
pub struct UserSettingsEndpoint {
    pub access_token: String,
}

impl Endpoint for UserSettingsEndpoint {
    type Output = TraktUserSettings;

    fn path(&self) -> String {
        "users/settings".to_string()
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraktMovie {
    pub title: Option<String>,
    pub year: Option<i32>,
    pub ids: TraktItemIds,
    /// Minutes. Only sent with `extended=full`.
    pub runtime: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraktShow {
    pub title: Option<String>,
    pub year: Option<i32>,
    pub ids: TraktItemIds,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TraktEpisode {
    pub season: i64,
    pub number: i64,
    pub title: Option<String>,
    #[serde(default)]
    pub ids: TraktItemIds,
    /// Minutes. Only sent with `extended=full`.
    pub runtime: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WatchedMovie {
    pub plays: i64,
    pub last_watched_at: Option<DateTime<Utc>>,
    pub movie: TraktMovie,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WatchedEpisode {
    pub number: i64,
    pub plays: i64,
    pub last_watched_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WatchedSeason {
    pub number: i64,
    #[serde(default)]
    pub episodes: Vec<WatchedEpisode>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WatchedShow {
    pub plays: i64,
    pub last_watched_at: Option<DateTime<Utc>>,
    pub show: TraktShow,
    /// `None` when Trakt leaves the key out, which it does for some accounts
    /// even without `extended=noseasons`. The episodes then have to come from
    /// [`EpisodeHistoryEndpoint`].
    #[serde(default)]
    pub seasons: Option<Vec<WatchedSeason>>,
}

/// `GET /sync/watched/movies`: every movie the user has played at least once.
#[derive(Clone)]
pub struct WatchedMoviesEndpoint {
    pub access_token: String,
}

impl Endpoint for WatchedMoviesEndpoint {
    type Output = Vec<WatchedMovie>;

    fn path(&self) -> String {
        "sync/watched/movies".to_string()
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

/// `GET /sync/watched/shows`: every show with at least one played episode,
/// down to the episode.
#[derive(Clone)]
pub struct WatchedShowsEndpoint {
    pub access_token: String,
}

impl Endpoint for WatchedShowsEndpoint {
    type Output = Vec<WatchedShow>;

    fn path(&self) -> String {
        "sync/watched/shows".to_string()
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

/// One play from the user's history.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HistoryEpisode {
    pub watched_at: Option<DateTime<Utc>>,
    pub episode: TraktEpisode,
    pub show: TraktShow,
}

#[derive(Debug, Clone, Serialize)]
struct PageParams {
    page: u32,
    limit: u32,
}

/// `GET /sync/history/episodes`: one page of episode plays, newest first.
/// Trakt clamps `limit` to its own maximum (250 today).
#[derive(Clone)]
pub struct EpisodeHistoryEndpoint {
    pub access_token: String,
    /// 1-based.
    pub page: u32,
    pub limit: u32,
}

impl Endpoint for EpisodeHistoryEndpoint {
    type Output = Vec<HistoryEpisode>;

    fn path(&self) -> String {
        "sync/history/episodes".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        PageParams {
            page: self.page,
            limit: self.limit,
        }
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

/// One play from the user's history, of either kind. A movie play has
/// `movie`; an episode play has `episode` and `show`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HistoryEntry {
    pub watched_at: Option<DateTime<Utc>>,
    pub movie: Option<TraktMovie>,
    pub episode: Option<TraktEpisode>,
    pub show: Option<TraktShow>,
}

#[derive(Debug, Clone, Serialize)]
struct WindowParams {
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    limit: u32,
}

/// `GET /sync/history/{movies,episodes}` limited to plays between `start_at`
/// and `end_at`. The window is what keeps this cheap, so one page is read.
#[derive(Clone)]
pub struct HistoryWindowEndpoint {
    pub access_token: String,
    /// Episodes when true, movies when false.
    pub episodes: bool,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
}

impl Endpoint for HistoryWindowEndpoint {
    type Output = Vec<HistoryEntry>;

    fn path(&self) -> String {
        if self.episodes {
            "sync/history/episodes".to_string()
        } else {
            "sync/history/movies".to_string()
        }
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        WindowParams {
            start_at: self.start_at,
            end_at: self.end_at,
            limit: 100,
        }
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackKind {
    Movie,
    Episode,
}

/// One paused playback. Trakt keeps a percentage, not a position.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PlaybackItem {
    /// 0-100.
    pub progress: f64,
    pub paused_at: Option<DateTime<Utc>>,
    #[serde(rename = "type")]
    pub kind: PlaybackKind,
    pub movie: Option<TraktMovie>,
    pub episode: Option<TraktEpisode>,
    pub show: Option<TraktShow>,
}

impl PlaybackItem {
    /// The runtime Trakt reports for the item, in minutes.
    pub fn runtime_minutes(&self) -> Option<i64> {
        match self.kind {
            PlaybackKind::Movie => {
                self.movie
                    .as_ref()?
                    .runtime
            }
            PlaybackKind::Episode => {
                self.episode
                    .as_ref()?
                    .runtime
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ExtendedParams {
    extended: &'static str,
}

/// `GET /sync/playback?extended=full`. `full` adds the runtimes needed to turn
/// `progress` into a position.
#[derive(Clone)]
pub struct PlaybackEndpoint {
    pub access_token: String,
}

impl Endpoint for PlaybackEndpoint {
    type Output = Vec<PlaybackItem>;

    fn path(&self) -> String {
        "sync/playback".to_string()
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        ExtendedParams { extended: "full" }
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

/// `GET /sync/playback/{movies,episodes}` limited to playbacks paused between
/// `start_at` and `end_at`.
#[derive(Clone)]
pub struct PlaybackWindowEndpoint {
    pub access_token: String,
    /// Episodes when true, movies when false.
    pub episodes: bool,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
}

impl Endpoint for PlaybackWindowEndpoint {
    type Output = Vec<PlaybackItem>;

    fn path(&self) -> String {
        if self.episodes {
            "sync/playback/episodes".to_string()
        } else {
            "sync/playback/movies".to_string()
        }
    }

    fn query_params(&self) -> impl serde::Serialize + '_ {
        WindowParams {
            start_at: self.start_at,
            end_at: self.end_at,
            limit: 100,
        }
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

// ---------------------------------------------------------------------------
// Pushing the user's activity
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrobbleAction {
    Start,
    Pause,
    Stop,
}

impl ScrobbleAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Pause => "pause",
            Self::Stop => "stop",
        }
    }
}

/// `POST /scrobble/{start,pause,stop}`. `item` is a `movie` or a `show` plus
/// `episode` object, as Trakt documents it; `progress` is 0-100. A stop at 80%
/// or more is recorded as a play, anything less as a paused playback. Trakt
/// answers 409 when the same item was scrobbled moments ago.
#[derive(Clone)]
pub struct ScrobbleEndpoint {
    pub access_token: String,
    pub action: ScrobbleAction,
    pub item: serde_json::Value,
    pub progress: f64,
}

impl Endpoint for ScrobbleEndpoint {
    type Output = serde_json::Value;

    fn path(&self) -> String {
        format!(
            "scrobble/{}",
            self.action
                .as_str()
        )
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }

    fn body(&self) -> Body {
        let mut body = self
            .item
            .clone();
        if let Some(obj) = body.as_object_mut() {
            obj.insert("progress".into(), serde_json::json!(self.progress));
        }
        Body::Json(body)
    }
}

/// `POST /sync/history` to add plays, or `/sync/history/remove` to remove
/// them. `items` holds `movies`, `shows`, `seasons` and `episodes` arrays.
#[derive(Clone)]
pub struct SyncHistoryEndpoint {
    pub access_token: String,
    pub remove: bool,
    pub items: serde_json::Value,
}

impl Endpoint for SyncHistoryEndpoint {
    type Output = serde_json::Value;

    fn path(&self) -> String {
        if self.remove {
            "sync/history/remove".to_string()
        } else {
            "sync/history".to_string()
        }
    }

    fn method(&self) -> Method {
        Method::POST
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }

    fn body(&self) -> Body {
        Body::Json(
            self.items
                .clone(),
        )
    }
}

/// When the user's plays and paused playbacks last changed, per item type.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ActivityTimes {
    #[serde(default)]
    pub watched_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub paused_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct LastActivities {
    #[serde(default)]
    pub all: Option<DateTime<Utc>>,
    #[serde(default)]
    pub movies: ActivityTimes,
    #[serde(default)]
    pub episodes: ActivityTimes,
}

/// `GET /sync/last_activities`: one cheap call that says whether anything
/// changed since a previous read.
#[derive(Clone)]
pub struct LastActivitiesEndpoint {
    pub access_token: String,
}

impl Endpoint for LastActivitiesEndpoint {
    type Output = LastActivities;

    fn path(&self) -> String {
        "sync/last_activities".to_string()
    }

    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
}

pub fn trakt_client(
    client_id: &str,
    base_url: &str,
) -> Result<RestClient<TraktAuth>, url::ParseError> {
    Ok(RestClient::new(base_url)?
        .with_auth(TraktAuth {
            client_id: client_id.to_string(),
        })
        .with_retry(crate::ExponentialBackoff::builder().build_with_max_retries(3)))
}

/// Client for the `/oauth` endpoints (device code, device token, refresh,
/// revoke). Unlike [`trakt_client`] it never retries and never sleeps on a
/// header-less 429:
/// - a device-token poll answered with 429 ("slow down") must come back to
///   the caller at once, which then waits for the next poll itself;
/// - Trakt rotates the refresh token on every successful refresh, so a
///   replayed refresh after a server-side success would be refused and sign
///   the user out.
pub fn trakt_oauth_client(
    client_id: &str,
    base_url: &str,
) -> Result<RestClient<TraktAuth>, url::ParseError> {
    Ok(RestClient::new(base_url)?
        .with_default_retry_after(std::time::Duration::ZERO)
        .with_auth(TraktAuth {
            client_id: client_id.to_string(),
        }))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::ClientError;
    use httpmock::{
        Method::{GET, POST},
        MockServer,
    };
    use serde_json::json;

    fn client(server: &MockServer) -> RestClient<TraktAuth> {
        trakt_client("cid", &server.base_url()).unwrap()
    }

    fn oauth_client(server: &MockServer) -> RestClient<TraktAuth> {
        trakt_oauth_client("cid", &server.base_url()).unwrap()
    }

    #[tokio::test]
    async fn a_slow_down_poll_returns_at_once_without_a_retry() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token");
            then.status(429);
        });

        let started = std::time::Instant::now();
        let err = oauth_client(&server)
            .execute(DeviceTokenEndpoint {
                device_code: "dev".into(),
                client_id: "cid".into(),
                client_secret: Some("secret".into()),
            })
            .await
            .err()
            .unwrap();

        assert!(matches!(err, ClientError::RateLimited { .. }), "got {err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn a_failed_refresh_is_sent_only_once() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/token");
            then.status(503);
        });

        let result = oauth_client(&server)
            .execute(RefreshTokenEndpoint {
                refresh_token: "rt".into(),
                client_id: "cid".into(),
                client_secret: Some("secret".into()),
            })
            .await;

        assert!(result.is_err());
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn device_code_is_requested_with_the_client_id() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/code")
                .header("trakt-api-key", "cid")
                .header("trakt-api-version", "2")
                .json_body(json!({ "client_id": "cid" }));
            then.status(200)
                .json_body(json!({
                    "device_code": "dev",
                    "user_code": "ABCD1234",
                    "verification_url": "https://trakt.tv/activate",
                    "expires_in": 600,
                    "interval": 5
                }));
        });

        let code = oauth_client(&server)
            .execute(DeviceCodeEndpoint {
                client_id: "cid".into(),
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(code.user_code, "ABCD1234");
        assert_eq!(code.interval, 5);
        assert_eq!(code.expires_in, 600);
    }

    #[tokio::test]
    async fn an_approved_device_returns_a_token_pair() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token")
                .json_body(json!({
                    "code": "dev",
                    "client_id": "cid",
                    "client_secret": "secret"
                }));
            then.status(200)
                .json_body(json!({
                    "access_token": "at",
                    "token_type": "bearer",
                    "expires_in": 86400,
                    "refresh_token": "rt",
                    "scope": "public",
                    "created_at": 1_700_000_000
                }));
        });

        let token = oauth_client(&server)
            .execute(DeviceTokenEndpoint {
                device_code: "dev".into(),
                client_id: "cid".into(),
                client_secret: Some("secret".into()),
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(token.access_token, "at");
        assert_eq!(token.refresh_token, "rt");
        assert_eq!(token.expires_at(), 1_700_086_400);
    }

    /// Trakt answers a poll with a bare status until the user decides. The
    /// caller reads it back off `ClientError::Http`.
    #[tokio::test]
    async fn a_pending_device_poll_surfaces_its_status() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token");
            then.status(400);
        });

        let err = oauth_client(&server)
            .execute(DeviceTokenEndpoint {
                device_code: "dev".into(),
                client_id: "cid".into(),
                client_secret: Some("secret".into()),
            })
            .await
            .err()
            .unwrap();

        let ClientError::Http { status, .. } = err else {
            panic!("expected an http status, got {err}");
        };
        assert_eq!(
            DevicePollStatus::from_status(status),
            Some(DevicePollStatus::Pending)
        );
    }

    #[test]
    fn device_poll_statuses_follow_trakts_table() {
        assert_eq!(
            DevicePollStatus::from_status(400),
            Some(DevicePollStatus::Pending)
        );
        assert_eq!(
            DevicePollStatus::from_status(429),
            Some(DevicePollStatus::SlowDown)
        );
        for status in [404, 409, 410, 418] {
            assert_eq!(
                DevicePollStatus::from_status(status),
                Some(DevicePollStatus::Rejected),
                "{status}"
            );
        }
        assert_eq!(DevicePollStatus::from_status(500), None);
    }

    #[tokio::test]
    async fn refresh_sends_the_oob_redirect_and_grant_type() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/token")
                .json_body(json!({
                    "refresh_token": "rt",
                    "client_id": "cid",
                    "client_secret": "secret",
                    "redirect_uri": "urn:ietf:wg:oauth:2.0:oob",
                    "grant_type": "refresh_token"
                }));
            then.status(200)
                .json_body(json!({
                    "access_token": "at2",
                    "refresh_token": "rt2",
                    "expires_in": 86400,
                    "created_at": 1
                }));
        });

        let token = oauth_client(&server)
            .execute(RefreshTokenEndpoint {
                refresh_token: "rt".into(),
                client_id: "cid".into(),
                client_secret: Some("secret".into()),
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(token.access_token, "at2");
    }

    /// Apps created since Trakt stopped issuing secrets have none: the
    /// field must be left out, not sent blank. `json_body` matches the whole
    /// body, so an extra `client_secret` key fails these.
    #[tokio::test]
    async fn an_app_without_a_secret_polls_with_only_code_and_client_id() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/device/token")
                .json_body(json!({ "code": "dev", "client_id": "cid" }));
            then.status(200)
                .json_body(json!({
                    "access_token": "at",
                    "token_type": "bearer",
                    "expires_in": 604800,
                    "refresh_token": "rt",
                    "scope": "public",
                    "created_at": 1_700_000_000
                }));
        });

        let token = oauth_client(&server)
            .execute(DeviceTokenEndpoint {
                device_code: "dev".into(),
                client_id: "cid".into(),
                client_secret: None,
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(token.access_token, "at");
    }

    #[tokio::test]
    async fn an_app_without_a_secret_refreshes_without_one() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/token")
                .json_body(json!({
                    "refresh_token": "rt",
                    "client_id": "cid",
                    "redirect_uri": "urn:ietf:wg:oauth:2.0:oob",
                    "grant_type": "refresh_token"
                }));
            then.status(200)
                .json_body(json!({
                    "access_token": "at2",
                    "refresh_token": "rt2",
                    "expires_in": 604800,
                    "created_at": 1
                }));
        });

        let token = oauth_client(&server)
            .execute(RefreshTokenEndpoint {
                refresh_token: "rt".into(),
                client_id: "cid".into(),
                client_secret: None,
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(token.refresh_token, "rt2");
    }

    #[tokio::test]
    async fn revoke_sends_the_secret_only_when_there_is_one() {
        let server = MockServer::start();
        let without = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/revoke")
                .json_body(json!({ "token": "at", "client_id": "cid" }));
            then.status(200);
        });
        let with = server.mock(|when, then| {
            when.method(POST)
                .path("/oauth/revoke")
                .json_body(
                    json!({ "token": "at", "client_id": "cid", "client_secret": "s" }),
                );
            then.status(200);
        });

        for secret in [None, Some("s".to_string())] {
            let _ = oauth_client(&server)
                .execute(RevokeTokenEndpoint {
                    access_token: "at".into(),
                    client_id: "cid".into(),
                    client_secret: secret,
                })
                .await;
        }

        without.assert_hits(1);
        with.assert_hits(1);
    }

    #[tokio::test]
    async fn user_calls_carry_the_bearer_token() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(GET)
                .path("/users/settings")
                .header("authorization", "Bearer at");
            then.status(200)
                .json_body(json!({ "user": { "username": "sean" } }));
        });

        let settings = client(&server)
            .execute(UserSettingsEndpoint {
                access_token: "at".into(),
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(
            settings
                .user
                .username,
            "sean"
        );
    }

    #[tokio::test]
    async fn a_rejected_token_is_unauthorized() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/users/settings");
            then.status(401);
        });

        let err = client(&server)
            .execute(UserSettingsEndpoint {
                access_token: "stale".into(),
            })
            .await
            .err()
            .unwrap();

        assert!(matches!(err, ClientError::Unauthorized), "{err}");
    }

    #[tokio::test]
    async fn watched_shows_parse_down_to_the_episode() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/shows");
            then.status(200)
                .json_body(json!([{
                    "plays": 2,
                    "last_watched_at": "2024-03-02T20:00:00.000Z",
                    "last_updated_at": "2024-03-02T20:00:00.000Z",
                    "show": {
                        "title": "Breaking Bad",
                        "year": 2008,
                        "ids": { "trakt": 1388, "slug": "breaking-bad", "tvdb": 81189, "imdb": "tt0903747", "tmdb": 1396 }
                    },
                    "seasons": [{
                        "number": 1,
                        "episodes": [
                            { "number": 1, "plays": 1, "last_watched_at": "2024-03-01T20:00:00.000Z" },
                            { "number": 2, "plays": 1, "last_watched_at": "2024-03-02T20:00:00.000Z" }
                        ]
                    }]
                }]));
        });

        let shows = client(&server)
            .execute(WatchedShowsEndpoint {
                access_token: "at".into(),
            })
            .await
            .unwrap();

        let show = &shows[0];
        assert_eq!(
            show.show
                .ids
                .tvdb,
            Some(81189)
        );
        assert_eq!(
            show.show
                .ids
                .imdb
                .as_deref(),
            Some("tt0903747")
        );
        let seasons = show
            .seasons
            .as_ref()
            .unwrap();
        assert_eq!(seasons[0].episodes[1].number, 2);
        assert!(
            seasons[0].episodes[1]
                .last_watched_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_watched_show_without_seasons_says_so() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/shows");
            then.status(200)
                .json_body(json!([{
                    "plays": 3,
                    "last_watched_at": "2024-03-02T20:00:00.000Z",
                    "last_updated_at": "2024-03-02T20:00:00.000Z",
                    "reset_at": null,
                    "show": { "title": "Breaking Bad", "year": 2008, "ids": { "trakt": 1388 } }
                }]));
        });

        let shows = client(&server)
            .execute(WatchedShowsEndpoint {
                access_token: "at".into(),
            })
            .await
            .unwrap();

        assert!(
            shows[0]
                .seasons
                .is_none()
        );
    }

    #[tokio::test]
    async fn episode_history_pages_parse_the_show_and_episode() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(GET)
                .path("/sync/history/episodes")
                .query_param("page", "2")
                .query_param("limit", "250")
                .header("authorization", "Bearer at");
            then.status(200)
                .json_body(json!([{
                    "id": 1982346,
                    "watched_at": "2024-03-02T20:00:00.000Z",
                    "action": "scrobble",
                    "type": "episode",
                    "episode": {
                        "season": 1, "number": 2, "title": "Cat's in the Bag...",
                        "ids": { "trakt": 74, "tvdb": 349233, "imdb": "tt1054724", "tmdb": 62086 }
                    },
                    "show": {
                        "title": "Breaking Bad", "year": 2008, "aired_episodes": 62,
                        "ids": { "trakt": 1388, "slug": "breaking-bad", "tvdb": 81189, "imdb": "tt0903747", "tmdb": 1396, "plex": { "guid": null, "slug": null } }
                    }
                }]));
        });

        let page = client(&server)
            .execute(EpisodeHistoryEndpoint {
                access_token: "at".into(),
                page: 2,
                limit: 250,
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(
            page[0]
                .show
                .ids
                .tvdb,
            Some(81189)
        );
        assert_eq!(
            (
                page[0]
                    .episode
                    .season,
                page[0]
                    .episode
                    .number
            ),
            (1, 2)
        );
        assert!(
            page[0]
                .watched_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn watched_movies_parse_their_ids() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/movies");
            then.status(200)
                .json_body(json!([{
                    "plays": 3,
                    "last_watched_at": "2024-01-01T00:00:00.000Z",
                    "movie": {
                        "title": "Heat",
                        "year": 1995,
                        "ids": { "trakt": 1, "slug": "heat-1995", "imdb": "tt0113277", "tmdb": 949 }
                    }
                }]));
        });

        let movies = client(&server)
            .execute(WatchedMoviesEndpoint {
                access_token: "at".into(),
            })
            .await
            .unwrap();

        assert_eq!(movies[0].plays, 3);
        assert_eq!(
            movies[0]
                .movie
                .ids
                .tmdb,
            Some(949)
        );
    }

    #[tokio::test]
    async fn playback_asks_for_runtimes_and_reads_them_per_kind() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(GET)
                .path("/sync/playback")
                .query_param("extended", "full");
            then.status(200)
                .json_body(json!([
                    {
                        "progress": 25.0,
                        "paused_at": "2024-01-01T00:00:00.000Z",
                        "id": 1,
                        "type": "movie",
                        "movie": { "title": "Heat", "year": 1995, "runtime": 170, "ids": { "imdb": "tt0113277" } }
                    },
                    {
                        "progress": 50.5,
                        "paused_at": "2024-01-02T00:00:00.000Z",
                        "id": 2,
                        "type": "episode",
                        "episode": { "season": 1, "number": 3, "runtime": 47, "ids": { "trakt": 73484 } },
                        "show": { "title": "Breaking Bad", "year": 2008, "ids": { "tvdb": 81189 } }
                    }
                ]));
        });

        let items = client(&server)
            .execute(PlaybackEndpoint {
                access_token: "at".into(),
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(items[0].kind, PlaybackKind::Movie);
        assert_eq!(items[0].runtime_minutes(), Some(170));
        assert_eq!(items[1].kind, PlaybackKind::Episode);
        assert_eq!(items[1].runtime_minutes(), Some(47));
        assert_eq!(
            items[1]
                .episode
                .as_ref()
                .unwrap()
                .number,
            3
        );
    }

    #[tokio::test]
    async fn a_scrobble_posts_the_item_with_its_progress_and_token() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/scrobble/pause")
                .header("authorization", "Bearer at")
                .json_body(json!({
                    "movie": { "ids": { "tmdb": 949 } },
                    "progress": 42.5
                }));
            then.status(201)
                .json_body(json!({ "id": 1, "action": "pause", "progress": 42.5 }));
        });

        client(&server)
            .execute(ScrobbleEndpoint {
                access_token: "at".into(),
                action: ScrobbleAction::Pause,
                item: json!({ "movie": { "ids": { "tmdb": 949 } } }),
                progress: 42.5,
            })
            .await
            .unwrap();

        mock.assert();
    }

    #[tokio::test]
    async fn history_adds_and_removes_go_to_their_own_paths() {
        let server = MockServer::start();
        let items = json!({ "movies": [{ "ids": { "imdb": "tt0113277" } }] });
        let add = server.mock(|when, then| {
            when.method(POST)
                .path("/sync/history")
                .json_body(items.clone());
            then.status(201)
                .json_body(json!({ "added": { "movies": 1 } }));
        });
        let remove = server.mock(|when, then| {
            when.method(POST)
                .path("/sync/history/remove")
                .json_body(items.clone());
            then.status(200)
                .json_body(json!({ "deleted": { "movies": 1 } }));
        });

        for remove in [false, true] {
            client(&server)
                .execute(SyncHistoryEndpoint {
                    access_token: "at".into(),
                    remove,
                    items: items.clone(),
                })
                .await
                .unwrap();
        }

        add.assert();
        remove.assert();
    }

    #[tokio::test]
    async fn last_activities_read_play_and_pause_times_per_kind() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(GET)
                .path("/sync/last_activities")
                .header("authorization", "Bearer at");
            then.status(200)
                .json_body(json!({
                    "all": "2024-03-01T00:00:00.000Z",
                    "movies": {
                        "watched_at": "2024-02-01T00:00:00.000Z",
                        "paused_at": "2024-02-02T00:00:00.000Z",
                        "rated_at": "2024-03-01T00:00:00.000Z"
                    },
                    "episodes": { "watched_at": "2024-01-01T00:00:00.000Z" },
                    "shows": { "rated_at": "2024-01-01T00:00:00.000Z" }
                }));
        });

        let activity = client(&server)
            .execute(LastActivitiesEndpoint {
                access_token: "at".into(),
            })
            .await
            .unwrap();

        mock.assert();
        assert_eq!(
            activity
                .movies
                .paused_at
                .map(|t| t.to_rfc3339()),
            Some("2024-02-02T00:00:00+00:00".to_string())
        );
        assert!(
            activity
                .episodes
                .paused_at
                .is_none()
        );
    }
}
