//! AniList GraphQL client: the signed-in user, their anime list, one entry
//! with its episode count, and saving list progress.
//!
//! Every call is a `POST` of `{ query, variables }` to one URL. AniList
//! answers GraphQL errors (a bad id, a missing permission) with a body that
//! carries `errors` and no `data`; [`GraphQlResponse::into_data`] turns that
//! into a [`ClientError`]. A rejected token comes back as HTTP 400 or 401 with
//! the message "Invalid token" and is mapped to [`ClientError::Unauthorized`].

use crate::{Auth, Body, ClientError, Endpoint, RestClient};
use http::{HeaderMap, HeaderValue, Method, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::marker::PhantomData;

pub const API_URL: &str = "https://graphql.anilist.co";

/// What every call carries, whoever it is for. The User-Agent matters:
/// AniList sits behind Cloudflare, which turns away some clients' defaults.
#[derive(Clone, Debug)]
pub struct AniListAuth;

impl Auth for AniListAuth {
    fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("Accept", "application/json")
            .header("User-Agent", "remux")
    }
}

/// The user's access token. It goes on each call rather than on the client,
/// as with Trakt's `/sync` calls: one client serves every connected user.
fn bearer(access_token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {access_token}")) {
        headers.insert(header::AUTHORIZATION, value);
    }
    headers
}

/// One GraphQL call answering `T`. Built by [`viewer`], [`anime_list`],
/// [`last_change`], [`media_entry`] and [`save_entry`], run by [`query`].
#[derive(Clone)]
pub struct Query<T> {
    access_token: String,
    query: &'static str,
    variables: serde_json::Value,
    output: PhantomData<fn() -> T>,
}

impl<T> Query<T> {
    fn new(
        access_token: &str,
        query: &'static str,
        variables: serde_json::Value,
    ) -> Self {
        Self {
            access_token: access_token.to_string(),
            query,
            variables,
            output: PhantomData,
        }
    }
}

impl<T> Endpoint for Query<T>
where
    T: DeserializeOwned + Clone + Serialize + Send + Sync + 'static,
{
    type Output = GraphQlResponse<T>;

    fn path(&self) -> String {
        String::new()
    }
    fn method(&self) -> Method {
        Method::POST
    }
    fn headers(&self) -> HeaderMap {
        bearer(&self.access_token)
    }
    fn body(&self) -> Body {
        Body::Json(
            serde_json::json!({ "query": self.query, "variables": self.variables }),
        )
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphQlError {
    pub message: String,
    #[serde(default)]
    pub status: Option<u16>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphQlResponse<T> {
    pub data: Option<T>,
    #[serde(default)]
    pub errors: Vec<GraphQlError>,
}

impl<T> GraphQlResponse<T> {
    /// The data, or the first GraphQL error as a [`ClientError`].
    pub fn into_data(self) -> Result<T, ClientError> {
        match (
            self.data,
            self.errors
                .into_iter()
                .next(),
        ) {
            (Some(data), None) => Ok(data),
            // A GraphQL error without a status is the query's fault.
            (_, Some(err)) => Err(error_from(
                err.status
                    .unwrap_or(400),
                &err.message,
            )),
            (None, None) => Err(ClientError::Other(anyhow::anyhow!(
                "AniList answered without data"
            ))),
        }
    }
}

fn error_from(status: u16, message: &str) -> ClientError {
    if status == 401 || message.eq_ignore_ascii_case("invalid token") {
        ClientError::Unauthorized
    } else {
        ClientError::Http {
            status,
            message: message.to_string(),
            endpoint: None,
            body: None,
        }
    }
}

/// HTTP errors carry the same `errors` array as GraphQL ones.
fn map_error(status: u16, _endpoint: &str, body: &str) -> ClientError {
    let message = serde_json::from_str::<GraphQlResponse<serde_json::Value>>(body)
        .ok()
        .and_then(|r| {
            r.errors
                .into_iter()
                .next()
        })
        .map(|e| e.message)
        .unwrap_or_else(|| "http error".to_string());
    error_from(status, &message)
}

/// A date AniList may know only partly (year, or year and month).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct FuzzyDate {
    pub year: Option<i32>,
    pub month: Option<u32>,
    pub day: Option<u32>,
}

impl FuzzyDate {
    /// The day it names, with a missing month or day taken as the first.
    /// `None` without a year.
    pub fn to_date(self) -> Option<chrono::NaiveDate> {
        chrono::NaiveDate::from_ymd_opt(
            self.year?,
            self.month
                .unwrap_or(1),
            self.day
                .unwrap_or(1),
        )
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, strum_macros::Display,
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[strum(serialize_all = "SCREAMING_SNAKE_CASE")]
pub enum MediaListStatus {
    Current,
    Planning,
    Completed,
    Dropped,
    Paused,
    Repeating,
}

// ------------------------------------------------------------------ Viewer

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Viewer {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ViewerData {
    pub viewer: Viewer,
}

/// The user the token belongs to.
pub fn viewer(access_token: &str) -> Query<ViewerData> {
    Query::new(
        access_token,
        "query { Viewer { id } }",
        serde_json::json!({}),
    )
}

// ------------------------------------------------------------------ Anime list

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaListEntry {
    pub media_id: i64,
    pub status: Option<MediaListStatus>,
    /// Episodes watched.
    #[serde(default)]
    pub progress: i64,
    /// Unix time of the entry's last change.
    pub updated_at: Option<i64>,
    #[serde(default)]
    pub started_at: FuzzyDate,
    #[serde(default)]
    pub completed_at: FuzzyDate,
    pub media: Option<EpisodeCount>,
}

impl MediaListEntry {
    /// The anime's episode count, when AniList knows it.
    pub fn episodes(&self) -> Option<i64> {
        self.media
            .as_ref()
            .and_then(|m| m.episodes)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EpisodeCount {
    /// `None` while airing with no total announced.
    pub episodes: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MediaListGroup {
    #[serde(default)]
    pub entries: Vec<MediaListEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MediaListCollection {
    #[serde(default)]
    pub lists: Vec<MediaListGroup>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaListCollectionData {
    pub media_list_collection: MediaListCollection,
}

impl MediaListCollectionData {
    /// Every entry once: AniList repeats an entry in each custom list it is
    /// in, so of a repeated media id the one with the most progress is kept.
    pub fn entries(self) -> Vec<MediaListEntry> {
        let mut by_media: std::collections::BTreeMap<i64, MediaListEntry> =
            Default::default();
        for entry in self
            .media_list_collection
            .lists
            .into_iter()
            .flat_map(|l| l.entries)
        {
            match by_media.get(&entry.media_id) {
                Some(seen) if seen.progress >= entry.progress => {}
                _ => {
                    by_media.insert(entry.media_id, entry);
                }
            }
        }
        by_media
            .into_values()
            .collect()
    }
}

const ANIME_LIST_QUERY: &str = "query ($userId: Int) {
  MediaListCollection(userId: $userId, type: ANIME, status_not_in: [PLANNING]) {
    lists { entries {
      mediaId status progress updatedAt
      startedAt { year month day } completedAt { year month day }
      media { episodes }
    } }
  }
}";

/// The user's whole anime list in one call, without "planning" entries.
pub fn anime_list(access_token: &str, user_id: i64) -> Query<MediaListCollectionData> {
    Query::new(
        access_token,
        ANIME_LIST_QUERY,
        serde_json::json!({ "userId": user_id }),
    )
}

// ------------------------------------------------------------------ Last change

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatedAt {
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LastChangePage {
    #[serde(default)]
    pub media_list: Vec<UpdatedAt>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct LastChangeData {
    pub page: LastChangePage,
}

impl LastChangeData {
    /// Unix time of the newest change to any anime entry.
    pub fn updated_at(&self) -> Option<i64> {
        self.page
            .media_list
            .first()
            .and_then(|e| e.updated_at)
    }
}

/// When the user last changed their anime list: one entry, newest first.
/// Cheap enough to ask before every import. Like [`anime_list`] it leaves
/// "planning" entries out, so planning something does not start an import
/// that finds nothing new.
pub fn last_change(access_token: &str, user_id: i64) -> Query<LastChangeData> {
    Query::new(
        access_token,
        "query ($userId: Int) { Page(perPage: 1) {
           mediaList(userId: $userId, type: ANIME, status_not_in: [PLANNING], sort: UPDATED_TIME_DESC) { updatedAt }
         } }",
        serde_json::json!({ "userId": user_id }),
    )
}

// ------------------------------------------------------------------ One entry

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerEntry {
    pub status: Option<MediaListStatus>,
    #[serde(default)]
    pub progress: i64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaWithEntry {
    /// Known episode count; `None` while airing with no total announced.
    pub episodes: Option<i64>,
    pub media_list_entry: Option<ViewerEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaWithEntryData {
    /// `null`, next to an error, for an id AniList does not know.
    pub media: Option<MediaWithEntry>,
}

/// An anime with the token user's own list entry for it, if any.
pub fn media_entry(access_token: &str, media_id: i64) -> Query<MediaWithEntryData> {
    Query::new(
        access_token,
        "query ($id: Int) { Media(id: $id, type: ANIME) {
           episodes mediaListEntry { status progress }
         } }",
        serde_json::json!({ "id": media_id }),
    )
}

// ------------------------------------------------------------------ Save progress

/// `SaveMediaListEntry`: creates or updates the user's entry. A status left
/// `None` is not sent, so AniList keeps the entry's own. AniList fills in the
/// rest itself: a new entry starts as `CURRENT` today, and progress reaching
/// the episode count completes it.
pub fn save_entry(
    access_token: &str,
    media_id: i64,
    progress: i64,
    status: Option<MediaListStatus>,
) -> Query<serde_json::Value> {
    let mut variables =
        serde_json::json!({ "mediaId": media_id, "progress": progress });
    if let Some(status) = status {
        variables["status"] = serde_json::json!(status);
    }
    Query::new(
        access_token,
        "mutation ($mediaId: Int, $status: MediaListStatus, $progress: Int) {
           SaveMediaListEntry(mediaId: $mediaId, status: $status, progress: $progress) { id }
         }",
        variables,
    )
}

/// Client for [`API_URL`] (or a test server). AniList sends `Retry-After` on
/// its 429s, which the client's rate-limit handling honours.
pub fn anilist_client(
    base_url: &str,
) -> Result<RestClient<AniListAuth>, url::ParseError> {
    Ok(RestClient::new(base_url)?
        .with_auth(AniListAuth)
        .with_error_mapper(map_error)
        .with_retry(crate::ExponentialBackoff::builder().build_with_max_retries(3)))
}

/// Runs `query` and unwraps its GraphQL `data`.
pub async fn query<T>(
    client: &RestClient<AniListAuth>,
    query: Query<T>,
) -> Result<T, ClientError>
where
    T: DeserializeOwned + Clone + Serialize + Send + Sync + 'static,
{
    client
        .execute(query)
        .await?
        .into_data()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use httpmock::{Method::POST, MockServer};
    use serde_json::json;

    fn client(server: &MockServer) -> RestClient<AniListAuth> {
        anilist_client(&server.base_url()).unwrap()
    }

    #[tokio::test]
    async fn the_last_change_leaves_planning_out_like_the_list() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .header("authorization", "Bearer at")
                .header("accept", "application/json")
                .body_contains("status_not_in: [PLANNING]")
                .body_contains("\"userId\":42");
            then.status(200)
                .json_body(json!({ "data": { "Page": {
                    "mediaList": [{ "updatedAt": 1_711_000_000 }]
                } } }));
        });

        let last = query(&client(&server), last_change("at", 42))
            .await
            .unwrap();

        mock.assert();
        assert_eq!(last.updated_at(), Some(1_711_000_000));
    }

    #[tokio::test]
    async fn an_invalid_token_is_unauthorized() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            // Cloudflare turns away calls without a User-Agent.
            when.method(POST)
                .header("authorization", "Bearer stale")
                .header_exists("user-agent");
            then.status(400)
                .json_body(json!({
                    "data": null,
                    "errors": [{ "message": "Invalid token", "status": 400 }]
                }));
        });

        let err = query(&client(&server), viewer("stale"))
            .await
            .err()
            .unwrap();

        mock.assert();
        assert!(matches!(err, ClientError::Unauthorized), "{err}");
    }

    #[tokio::test]
    async fn a_graphql_error_with_status_200_is_an_error() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST);
            then.status(200)
                .json_body(json!({
                    "data": { "Media": null },
                    "errors": [{ "message": "Not Found.", "status": 404 }]
                }));
        });

        let err = query(&client(&server), media_entry("at", 1))
            .await
            .err()
            .unwrap();

        let ClientError::Http {
            status, message, ..
        } = err
        else {
            panic!("expected an http error, got {err}");
        };
        assert_eq!(status, 404);
        assert_eq!(message, "Not Found.");

        // Without a status of its own the error is the query's, not "200".
        let bare = GraphQlResponse::<serde_json::Value> {
            data: None,
            errors: vec![GraphQlError {
                message: "Syntax Error".into(),
                status: None,
            }],
        };
        assert!(matches!(
            bare.into_data(),
            Err(ClientError::Http { status: 400, .. })
        ));
    }

    #[tokio::test]
    async fn the_anime_list_keeps_each_media_once_with_its_dates() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .body_contains("MediaListCollection")
                .body_contains("\"userId\":42");
            then.status(200)
                .json_body(json!({ "data": { "MediaListCollection": { "lists": [
                    { "entries": [
                        { "mediaId": 154587, "status": "COMPLETED", "progress": 28, "updatedAt": 1_711_000_000,
                          "startedAt": { "year": 2024, "month": 2, "day": 1 },
                          "completedAt": { "year": 2024, "month": 3, "day": 22 },
                          "media": { "episodes": 28 } },
                        { "mediaId": 1, "status": "CURRENT", "progress": 3, "updatedAt": null,
                          "startedAt": { "year": null, "month": null, "day": null },
                          "completedAt": { "year": null, "month": null, "day": null } }
                    ] },
                    { "entries": [
                        { "mediaId": 1, "status": "CURRENT", "progress": 2, "updatedAt": null, "startedAt": {}, "completedAt": {} }
                    ] }
                ] } } }));
        });

        let entries = query(&client(&server), anime_list("at", 42))
            .await
            .unwrap()
            .entries();

        mock.assert();
        assert_eq!(entries.len(), 2);
        let bebop = &entries[0];
        assert_eq!((bebop.media_id, bebop.progress), (1, 3));
        assert_eq!(
            bebop
                .started_at
                .to_date(),
            None
        );
        let frieren = &entries[1];
        assert_eq!(frieren.status, Some(MediaListStatus::Completed));
        assert_eq!(frieren.episodes(), Some(28));
        assert_eq!(bebop.episodes(), None);
        assert_eq!(
            frieren
                .completed_at
                .to_date(),
            chrono::NaiveDate::from_ymd_opt(2024, 3, 22)
        );
    }

    #[test]
    fn fuzzy_dates_fill_a_missing_month_and_day_with_the_first() {
        let year_only = FuzzyDate {
            year: Some(2019),
            month: None,
            day: None,
        };
        assert_eq!(
            year_only.to_date(),
            chrono::NaiveDate::from_ymd_opt(2019, 1, 1)
        );
        assert_eq!(FuzzyDate::default().to_date(), None);
    }
}
