//! AniList as a media tracker: each user pastes an access token, and their
//! anime list is imported as watched episodes of the matching series.
//!
//! AniList counts episodes per list entry ("12 of Jujutsu Kaisen 2nd
//! Season"), not per series and season, so every entry goes through the
//! anibridge mappings to the TMDB (or, failing that, TVDB) season and
//! episodes it covers. The file is fetched when first needed and checked for
//! a newer copy at most once a day.
//!
//! Played episodes, seasons and series go back as list progress, looked up
//! by their TMDB numbers. AniList keeps the dates: a new entry starts today,
//! and an entry whose progress reaches the episode count is completed today.
//! A new entry watched to its end is sent as completed, since AniList would
//! start it as watching.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use base64::Engine;
use remux_sdks::{
    ClientError, RestClient,
    anibridge::{self, Mappings, Provider},
    anilist::{self, MediaListEntry, MediaListStatus},
    remux::{AddonOption, AddonOptionType},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};
use tracing::{debug, warn};
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonPreset, AddonPresetRegistration,
    media_tracker::{
        AuthFlow, MediaTrackerAddon, MediaTrackerCapabilities, MediaTrackerCredentials,
        MediaTrackerCtx, MediaTrackerError, MediaTrackerEvent, MediaTrackerEventKind,
        MediaTrackerResult, MediaTrackerTarget, RemoteHistory, RemoteWatch,
        SyncDirection,
    },
};
use crate::db;

/// A finished episode, and a season or series marked played.
const PUSHED_EVENTS: [MediaTrackerEventKind; 2] = [
    MediaTrackerEventKind::PlaybackStop,
    MediaTrackerEventKind::MarkPlayed,
];
/// The mappings are rebuilt daily; asking more often finds nothing new.
const MAPPINGS_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub struct AniListPreset;

impl AddonPreset for AniListPreset {
    fn id(&self) -> &'static str {
        "anilist"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "anilist".to_string(),
            display_name: "AniList".to_string(),
            description: "Lets each user connect their AniList account and import \
                          their anime list as watched episodes."
                .to_string(),
            icon: None,
            supported_resources: vec![],
            supported_types: vec![],
            supported_resources_user: vec![],
            supported_types_user: vec![],
            options: vec![AddonOption {
                id: "client_id".to_string(),
                name: "Client ID".to_string(),
                description: Some(
                    "Create a client at https://anilist.co/settings/developer with the \
                     redirect URL \"https://anilist.co/api/v2/oauth/pin\", then paste \
                     its ID here."
                        .to_string(),
                ),
                required: true,
                default: None,
                kind: AddonOptionType::String,
            }],
        }
    }

    fn from_cfg(
        &self,
        addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let client_id = cfg["client_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("anilist: client_id is required"))?;
        let addon = Arc::new(AniListAddon::new(
            client_id.to_string(),
            anilist::API_URL,
            anibridge::MAPPINGS_URL,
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
    AddonPresetRegistration(|| Box::new(AniListPreset))
}

/// What a connection stores. AniList tokens last a year and cannot be
/// refreshed, so the expiry only decides when to ask for a new one.
#[derive(Clone, Serialize, Deserialize)]
struct AniListCredentials {
    access_token: String,
    user_id: i64,
    /// Unix seconds, from the token itself.
    expires_at: Option<i64>,
}

impl AniListCredentials {
    fn parse(creds: &MediaTrackerCredentials) -> MediaTrackerResult<Self> {
        serde_json::from_value(
            creds
                .expose()
                .clone(),
        )
        .map_err(|_| {
            MediaTrackerError::reauth("stored AniList credentials are unreadable")
        })
    }

    fn store(&self) -> MediaTrackerCredentials {
        remux_utils::Secret::new(serde_json::to_value(self).unwrap_or_default())
    }

    fn is_expired(&self) -> bool {
        self.expires_at
            .is_some_and(|at| at <= chrono::Utc::now().timestamp())
    }
}

/// The `exp` claim of a JWT, without checking its signature: AniList checks
/// that, this only tells when to ask for a new token.
fn token_expiry(token: &str) -> Option<i64> {
    let payload = token
        .split('.')
        .nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_i64()
}

/// AniList's errors, sorted by what the caller should do about them.
fn map_err(err: ClientError) -> MediaTrackerError {
    match err {
        ClientError::Unauthorized => {
            MediaTrackerError::reauth("AniList rejected the token")
        }
        ClientError::RateLimited { retry_after_secs } => {
            MediaTrackerError::retry_after(
                "AniList rate limit",
                Duration::from_secs(retry_after_secs),
            )
        }
        ClientError::Http { status, .. } if status >= 500 => {
            MediaTrackerError::retryable(format!("AniList returned {status}"))
        }
        ClientError::Http {
            status, message, ..
        } => MediaTrackerError::permanent(format!(
            "AniList returned {status}: {message}"
        )),
        ClientError::Transport(e) => MediaTrackerError::retryable(e.to_string()),
        other => MediaTrackerError::permanent(other.to_string()),
    }
}

struct CachedMappings {
    mappings: Arc<Mappings>,
    etag: Option<String>,
    next_check: Instant,
}

pub struct AniListAddon {
    client_id: String,
    client: RestClient<anilist::AniListAuth>,
    mappings_url: String,
    mappings: Mutex<Option<CachedMappings>>,
    /// One lock per AniList user, held while one of their events reads and
    /// writes entries, so two played episodes of one entry cannot both read
    /// the old progress. Per user, so one user's long push waiting on the
    /// rate limit does not hold up the others.
    pushing: Mutex<HashMap<i64, Arc<Mutex<()>>>>,
}

impl AniListAddon {
    /// `rate_limit` is shared by every user: AniList limits per address.
    pub fn new(
        client_id: String,
        base_url: &str,
        mappings_url: &str,
        rate_limit: remux_sdks::SharedRateLimit,
    ) -> Result<Self> {
        Ok(Self {
            client_id,
            client: anilist::anilist_client(base_url)?
                .with_shared_rate_limit(rate_limit),
            mappings_url: mappings_url.to_string(),
            mappings: Mutex::new(None),
            pushing: Mutex::new(HashMap::new()),
        })
    }

    /// The anibridge mappings, downloaded on first use and checked for a
    /// newer copy at most once a day. A failed check keeps the copy in hand
    /// until the next one is due.
    async fn mappings(&self) -> MediaTrackerResult<Arc<Mappings>> {
        let mut cached = self
            .mappings
            .lock()
            .await;
        if let Some(c) = cached
            .as_ref()
            .filter(|c| Instant::now() < c.next_check)
        {
            return Ok(c
                .mappings
                .clone());
        }
        let etag = cached
            .as_ref()
            .and_then(|c| {
                c.etag
                    .as_deref()
            });
        let fetched = anibridge::fetch(&self.mappings_url, etag).await;
        let next_check = Instant::now() + MAPPINGS_MAX_AGE;
        match (fetched, cached.as_mut()) {
            (Ok(anibridge::Fetched::Updated { mappings, etag }), _) => {
                let mappings = Arc::new(mappings);
                *cached = Some(CachedMappings {
                    mappings: mappings.clone(),
                    etag,
                    next_check,
                });
                Ok(mappings)
            }
            (fetched, Some(c)) => {
                if let Err(e) = fetched {
                    warn!(error = %e, "could not refresh the anibridge mappings, keeping the old copy");
                }
                c.next_check = next_check;
                Ok(c.mappings
                    .clone())
            }
            (fetched, None) => Err(MediaTrackerError::retryable(format!(
                "could not load the anibridge mappings: {}",
                fetched
                    .err()
                    .map_or("answered 304 unasked".into(), |e| e.to_string())
            ))),
        }
    }

    /// Raises the entry's progress to `episode`, capped at the episode
    /// count. Progress never goes down, and a completed entry is left alone;
    /// a rewatch counts on as AniList keeps it. Only an entry set aside
    /// (planned, paused, dropped) has its status sent, so it becomes
    /// watching again, and a new entry watched to its end, which AniList
    /// would otherwise start as watching.
    async fn push_progress(
        &self,
        access_token: &str,
        media_id: i64,
        episode: i64,
    ) -> MediaTrackerResult<()> {
        use MediaListStatus::{
            Completed, Current, Dropped, Paused, Planning, Repeating,
        };
        let media =
            anilist::query(&self.client, anilist::media_entry(access_token, media_id))
                .await
                .map_err(map_err)?
                .media
                .ok_or_else(|| {
                    MediaTrackerError::permanent(format!(
                        "AniList has no anime {media_id}"
                    ))
                })?;
        let progress = media
            .episodes
            .map_or(episode, |total| episode.min(total));
        let status = match media.media_list_entry {
            None => (media.episodes == Some(progress)).then_some(Completed),
            Some(entry) if progress <= entry.progress => return Ok(()),
            Some(entry) => match entry.status {
                Some(Completed) => return Ok(()),
                Some(Planning | Paused | Dropped) => Some(Current),
                Some(Current | Repeating) | None => None,
            },
        };
        anilist::query(
            &self.client,
            anilist::save_entry(access_token, media_id, progress, status),
        )
        .await
        .map_err(map_err)?;
        Ok(())
    }

    async fn viewer(&self, access_token: &str) -> MediaTrackerResult<anilist::Viewer> {
        Ok(anilist::query(&self.client, anilist::viewer(access_token))
            .await
            .map_err(map_err)?
            .viewer)
    }
}

/// Noon of a day AniList knows, as the time of a watch.
fn noon(date: anilist::FuzzyDate) -> Option<chrono::NaiveDateTime> {
    date.to_date()?
        .and_hms_opt(12, 0, 0)
}

/// Episodes an entry counts as watched. A rewatch in progress counts the
/// whole anime, which was finished before the rewatch began.
fn watched_progress(entry: &MediaListEntry) -> i64 {
    match (entry.status, entry.episodes()) {
        (Some(MediaListStatus::Repeating), Some(total)) => total.max(entry.progress),
        _ => entry.progress,
    }
}

/// When the entry's `episode` (of `progress`) was watched, spread evenly from
/// the day it was started to the day it was completed, or to its last change
/// while still running. Without a start day every episode gets the end; never
/// later than `now`.
fn watched_at(
    entry: &MediaListEntry,
    episode: i64,
    progress: i64,
    now: chrono::NaiveDateTime,
) -> Option<chrono::NaiveDateTime> {
    let start = noon(entry.started_at);
    let completed = matches!(
        entry.status,
        Some(MediaListStatus::Completed | MediaListStatus::Repeating)
    )
    .then(|| noon(entry.completed_at))
    .flatten();
    let end = completed.or_else(|| {
        entry
            .updated_at
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| t.naive_utc())
    });
    let at = match (start, end) {
        (Some(start), Some(end)) if end >= start && progress > 1 => {
            let span = (end - start).num_seconds();
            start
                + chrono::Duration::seconds(
                    span * (episode.min(progress) - 1) / (progress - 1),
                )
        }
        (start, end) => end.or(start)?,
    };
    Some(at.min(now))
}

/// The series episodes an entry covers, in one numbering only so no
/// episode is counted twice: TMDB's when the entry has one, else TVDB's.
fn watched_episodes(
    mappings: &Mappings,
    anilist_id: i64,
    progress: i64,
) -> Vec<anibridge::MappedEpisode> {
    let tmdb = mappings.watched_episodes(anilist_id, progress, Provider::Tmdb);
    if tmdb.is_empty() {
        mappings.watched_episodes(anilist_id, progress, Provider::Tvdb)
    } else {
        tmdb
    }
}

/// The entries a played item reaches, each with the item's last episode in
/// it: one episode, or each released episode of a season or series. The item
/// is looked up by its TMDB numbers, which the target carries; TVDB's would
/// be a guess, since a season number can mean another run there (Bleach's
/// season 2 is Thousand-Year Blood War on TMDB, the original series on TVDB).
/// An episode that would be two entries sends nothing.
fn played_entries(mappings: &Mappings, target: &MediaTrackerTarget) -> Vec<(i64, i64)> {
    let series = match target.kind {
        db::MediaKind::Series => Some(target),
        _ => target
            .series
            .as_deref(),
    };
    let Some(show) = series.and_then(|s| {
        s.ids
            .tmdb
    }) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    match (
        target
            .kind
            .clone(),
        target.season,
        target.episode,
    ) {
        (db::MediaKind::Episode, Some(season), Some(episode)) => {
            found = mappings.entry_episode(Provider::Tmdb, show, season, episode);
        }
        // Only the episodes marking it played marked, so a season still
        // airing does not reach AniList as finished.
        (db::MediaKind::Season | db::MediaKind::Series, ..) => {
            for &(season, episode) in &target.episodes {
                for (id, n) in
                    mappings.entry_episode(Provider::Tmdb, show, season, episode)
                {
                    push_max(&mut found, id, n);
                }
            }
        }
        _ => {}
    }
    found.sort_unstable();
    if target.kind == db::MediaKind::Episode && found.len() > 1 {
        debug!(title = %target.title, ?found, "episode maps to several AniList entries, sending nothing");
        return Vec::new();
    }
    found
}

/// Adds `(id, episode)`, keeping only the highest episode per entry.
fn push_max(found: &mut Vec<(i64, i64)>, id: i64, episode: i64) {
    match found
        .iter_mut()
        .find(|(seen, _)| *seen == id)
    {
        Some((_, best)) => *best = (*best).max(episode),
        None => found.push((id, episode)),
    }
}

/// One watched series episode, named as the mappings name it.
fn remote_watch(
    entry: &MediaListEntry,
    episode: &anibridge::MappedEpisode,
    at: Option<chrono::NaiveDateTime>,
) -> RemoteWatch {
    let show = Some(episode.show_id);
    RemoteWatch {
        ids: match episode.provider {
            Provider::Tmdb => db::ExternalIds {
                tmdb: show,
                ..Default::default()
            },
            Provider::Tvdb => db::ExternalIds {
                tvdb: show,
                ..Default::default()
            },
        },
        provider_id: Some(
            entry
                .media_id
                .to_string(),
        ),
        season: Some(episode.season),
        episode: Some(episode.episode),
        watched: true,
        position_ticks: None,
        watched_at: at,
        favorite: None,
        rating: None,
    }
}

#[async_trait]
impl AddonKind for AniListAddon {
    fn id(&self) -> &'static str {
        "anilist"
    }
}

#[async_trait]
impl MediaTrackerAddon for AniListAddon {
    fn capabilities(&self) -> MediaTrackerCapabilities {
        MediaTrackerCapabilities {
            auth_flow: AuthFlow::Token,
            connect_fields: vec![AddonOption {
                id: "token".to_string(),
                name: "Access token".to_string(),
                description: Some(format!(
                    "Sign in at https://anilist.co/api/v2/oauth/authorize?client_id={}\
                     &response_type=token and paste the token AniList shows.",
                    self.client_id
                )),
                required: true,
                default: None,
                kind: AddonOptionType::Password,
            }],
            history_import: true,
            watch_state_sync: SyncDirection::Both,
            supported_events: PUSHED_EVENTS.to_vec(),
            default_event_filter: PUSHED_EVENTS.to_vec(),
            ..Default::default()
        }
    }

    async fn connect_with_token(
        &self,
        fields: &serde_json::Value,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<MediaTrackerCredentials> {
        let token = fields["token"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                MediaTrackerError::permanent("an AniList access token is required")
            })?;
        let mut creds = AniListCredentials {
            access_token: token.to_string(),
            user_id: 0,
            expires_at: token_expiry(token),
        };
        if creds.is_expired() {
            return Err(MediaTrackerError::reauth("this AniList token has expired"));
        }
        creds.user_id = self
            .viewer(token)
            .await?
            .id;
        Ok(creds.store())
    }

    /// AniList has no refresh: an expired token needs a new one.
    async fn refresh(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<MediaTrackerCredentials> {
        if AniListCredentials::parse(creds)?.is_expired() {
            return Err(MediaTrackerError::reauth("the AniList token has expired"));
        }
        Ok(creds.clone())
    }

    /// Each entry the played item reaches goes up to the item's last episode
    /// in it. Imported plays never get here: an import emits no events.
    async fn on_event(
        &self,
        event: &MediaTrackerEvent,
        target: &MediaTrackerTarget,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        match event {
            MediaTrackerEvent::PlaybackStop { played: true, .. }
            | MediaTrackerEvent::MarkPlayed => {}
            MediaTrackerEvent::PlaybackStop { .. } => return Ok(()),
            other => {
                return Err(MediaTrackerError::unsupported(
                    &other
                        .kind()
                        .to_string(),
                ));
            }
        }
        let creds = AniListCredentials::parse(creds)?;
        let access_token = creds.access_token;
        let mappings = self
            .mappings()
            .await?;
        let lock = Arc::clone(
            self.pushing
                .lock()
                .await
                .entry(creds.user_id)
                .or_default(),
        );
        let _one_at_a_time = lock
            .lock()
            .await;
        // One entry AniList refuses does not hold back the others.
        let mut failed = None;
        for (media_id, episode) in played_entries(&mappings, target) {
            if let Err(e) = self
                .push_progress(&access_token, media_id, episode)
                .await
            {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// When any anime entry last changed.
    async fn activity_marker(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Option<String>> {
        let creds = AniListCredentials::parse(creds)?;
        let last = anilist::query(
            &self.client,
            anilist::last_change(&creds.access_token, creds.user_id),
        )
        .await
        .map_err(map_err)?;
        Ok(last
            .updated_at()
            .map(|t| t.to_string()))
    }

    /// Every entry the user has started, as one watched row per series
    /// episode it covers. An entry the mappings do not know is left out.
    async fn import_history(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<RemoteHistory> {
        let creds = AniListCredentials::parse(creds)?;
        let entries = anilist::query(
            &self.client,
            anilist::anime_list(&creds.access_token, creds.user_id),
        )
        .await
        .map_err(map_err)?
        .entries();
        // Without the mappings no entry can be placed: fail where the
        // connection shows it rather than import nothing.
        let mappings = self
            .mappings()
            .await?;
        let now = chrono::Utc::now().naive_utc();
        let mut watches = Vec::new();
        for entry in &entries {
            let progress = watched_progress(entry);
            for episode in watched_episodes(&mappings, entry.media_id, progress) {
                let at = watched_at(entry, episode.anilist_episode, progress, now);
                watches.push(remote_watch(entry, &episode, at));
            }
        }
        // Never complete: an entry dropped from the mappings, or numbered
        // anew there, must not read as un-watched and un-play the library.
        Ok(RemoteHistory {
            watches,
            complete: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::{Method::POST, MockServer};
    use serde_json::json;

    fn ctx() -> MediaTrackerCtx {
        MediaTrackerCtx {
            config: Arc::new(crate::Config::default()),
        }
    }

    /// The mappings of Jujutsu Kaisen and its second season, and Solo
    /// Leveling, as the 2026-11-22 file has them.
    fn mappings_json() -> serde_json::Value {
        json!({
            "$meta": { "schema_version": "3.0.3" },
            "anilist:113415": {
                "tmdb_show:95479:s1": { "1-24": "1-24" },
                "tvdb_show:377543:s1": { "1-24": "1-24" }
            },
            "anilist:145064": {
                "tmdb_show:95479:s2": { "1-23": "1-23" },
                "tvdb_show:377543:s2": { "1-23": "1-23" }
            },
            "anilist:151807": { "tvdb_show:389597:s1": { "1-12": "1-12" } },
            // Solo Leveling's second season: TMDB counts on in season 1
            // (where the first season has no mapping), TVDB starts season 2.
            "anilist:176496": {
                "tmdb_show:127532:s1": { "1-13": "13-25" },
                "tvdb_show:389597:s2": { "1-13": "1-13" }
            },
            // Re:ZERO and its second season: TMDB counts on in season 1,
            // TVDB starts season 2.
            "anilist:21355": {
                "tmdb_show:65942:s1": { "1-25": "1-25" },
                "tvdb_show:305089:s1": { "1-25": "1-25" }
            },
            "anilist:108632": {
                "tmdb_show:65942:s1": { "1-13": "26-38" },
                "tvdb_show:305089:s2": { "1-13": "1-13" }
            }
        })
    }

    fn serve_mappings(server: &MockServer) -> httpmock::Mock<'_> {
        serve_these_mappings(server, mappings_json())
    }

    fn serve_these_mappings(
        server: &MockServer,
        mappings: serde_json::Value,
    ) -> httpmock::Mock<'_> {
        server.mock(|when, then| {
            when.path("/mappings.json");
            then.status(200)
                .header("etag", "\"v1\"")
                .body(mappings.to_string());
        })
    }

    fn addon(server: &MockServer) -> AniListAddon {
        AniListAddon::new(
            "cid".into(),
            &server.base_url(),
            &server.url("/mappings.json"),
            remux_sdks::SharedRateLimit::new(),
        )
        .unwrap()
    }

    /// A JWT with only an `exp` claim; AniList's carry more.
    fn jwt(exp: i64) -> String {
        let part = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        format!(
            "{}.{}.sig",
            part(json!({ "alg": "RS256" })),
            part(json!({ "exp": exp }))
        )
    }

    fn creds(expires_at: Option<i64>) -> MediaTrackerCredentials {
        AniListCredentials {
            access_token: "at".into(),
            user_id: 42,
            expires_at,
        }
        .store()
    }

    fn entry(value: serde_json::Value) -> MediaListEntry {
        serde_json::from_value(value).unwrap()
    }

    fn day(y: i32, m: u32, d: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
    }

    #[test]
    fn the_preset_needs_a_client_id_and_names_it_in_the_sign_in_link() {
        let config = crate::Config::default();
        assert!(
            AniListPreset
                .from_cfg(Uuid::nil(), &json!({}), &config)
                .is_err()
        );
        let caps = AniListPreset
            .from_cfg(Uuid::nil(), &json!({ "client_id": "1234" }), &config)
            .unwrap()
            .media_tracker
            .unwrap()
            .capabilities();
        assert_eq!(caps.auth_flow, AuthFlow::Token);
        assert!(caps.history_import);
        assert_eq!(caps.watch_state_sync, SyncDirection::Both);
        assert_eq!(caps.default_event_filter, caps.supported_events);
        let field = &caps.connect_fields[0];
        assert_eq!(field.id, "token");
        assert!(
            field
                .description
                .as_deref()
                .unwrap()
                .contains("oauth/authorize?client_id=1234&response_type=token")
        );
    }

    #[tokio::test]
    async fn a_token_is_checked_and_stored_with_its_user_and_expiry() {
        let server = MockServer::start();
        let token = jwt(4_102_444_800);
        let viewer = server.mock(|when, then| {
            when.method(POST)
                .header("authorization", format!("Bearer {token}"))
                .body_contains("Viewer");
            then.status(200)
                .json_body(
                    json!({ "data": { "Viewer": { "id": 42, "name": "test" } } }),
                );
        });

        let stored = addon(&server)
            .connect_with_token(&json!({ "token": format!(" {token} ") }), &ctx())
            .await
            .unwrap();

        viewer.assert();
        let stored = AniListCredentials::parse(&stored).unwrap();
        assert_eq!(stored.access_token, token);
        assert_eq!(stored.user_id, 42);
        assert_eq!(stored.expires_at, Some(4_102_444_800));
    }

    #[tokio::test]
    async fn a_rejected_or_expired_token_asks_for_a_new_one() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST);
            then.status(400)
                .json_body(json!({ "errors": [{ "message": "Invalid token", "status": 400 }] }));
        });
        let addon = addon(&server);

        let err = addon
            .connect_with_token(&json!({ "token": "nope" }), &ctx())
            .await
            .err()
            .unwrap();
        assert!(err.requires_reauth(), "{err}");

        let err = addon
            .connect_with_token(&json!({ "token": jwt(1) }), &ctx())
            .await
            .err()
            .unwrap();
        assert!(err.requires_reauth(), "{err}");

        let err = addon
            .connect_with_token(&json!({}), &ctx())
            .await
            .err()
            .unwrap();
        assert!(!err.is_retryable() && !err.requires_reauth(), "{err}");
    }

    #[tokio::test]
    async fn an_expired_connection_must_be_reconnected() {
        let server = MockServer::start();
        let addon = addon(&server);
        assert!(
            addon
                .refresh(&creds(None), &ctx())
                .await
                .is_ok()
        );
        assert!(
            addon
                .refresh(&creds(Some(4_102_444_800)), &ctx())
                .await
                .is_ok()
        );
        let err = addon
            .refresh(&creds(Some(1)), &ctx())
            .await
            .err()
            .unwrap();
        assert!(err.requires_reauth());
    }

    #[test]
    fn a_rate_limit_is_retried_after_the_given_time() {
        let err = map_err(ClientError::RateLimited {
            retry_after_secs: 60,
        });
        assert!(matches!(
            err,
            MediaTrackerError::Retryable {
                retry_after: Some(d),
                ..
            } if d == Duration::from_secs(60)
        ));
    }

    #[tokio::test]
    async fn the_marker_is_the_newest_list_change() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .body_contains("UPDATED_TIME_DESC");
            then.status(200)
                .json_body(json!({ "data": { "Page": { "mediaList": [{ "updatedAt": 1_765_000_000 }] } } }));
        });

        let marker = addon(&server)
            .activity_marker(&creds(None), &ctx())
            .await
            .unwrap();

        assert_eq!(marker.as_deref(), Some("1765000000"));
    }

    #[tokio::test]
    async fn the_import_rolls_entries_out_to_series_episodes() {
        let server = MockServer::start();
        let list = server.mock(|when, then| {
            when.method(POST)
                .body_contains("MediaListCollection")
                .body_contains("\"userId\":42");
            then.status(200)
                .json_body(json!({ "data": { "MediaListCollection": { "lists": [{ "entries": [
                    { "mediaId": 113415, "status": "COMPLETED", "progress": 24, "repeat": 0,
                      "updatedAt": 1_700_000_000,
                      "startedAt": { "year": 2024, "month": 1, "day": 1 },
                      "completedAt": { "year": 2024, "month": 1, "day": 24 },
                      "media": { "episodes": 24 } },
                    { "mediaId": 145064, "status": "CURRENT", "progress": 2, "repeat": 0,
                      "updatedAt": 1_704_067_200,
                      "startedAt": {}, "completedAt": {},
                      "media": { "episodes": 23 } },
                    { "mediaId": 151807, "status": "DROPPED", "progress": 1, "repeat": 0,
                      "updatedAt": null, "startedAt": {}, "completedAt": {},
                      "media": { "episodes": 12 } },
                    { "mediaId": 999, "status": "COMPLETED", "progress": 5, "repeat": 0,
                      "updatedAt": null, "startedAt": {}, "completedAt": {},
                      "media": { "episodes": 5 } }
                ] }] } } }));
        });
        let mappings = serve_mappings(&server);
        let addon = addon(&server);

        let history = addon
            .import_history(&creds(None), &ctx())
            .await
            .unwrap();

        list.assert();
        assert!(!history.complete);
        assert_eq!(
            history
                .watches
                .len(),
            24 + 2 + 1
        );
        let first = &history.watches[0];
        assert_eq!(
            first
                .ids
                .tmdb,
            Some(95479)
        );
        assert_eq!(
            first
                .ids
                .tvdb,
            None
        );
        assert_eq!(
            first
                .provider_id
                .as_deref(),
            Some("113415")
        );
        assert_eq!((first.season, first.episode), (Some(1), Some(1)));
        assert_eq!(first.watched_at, Some(day(2024, 1, 1)));
        assert_eq!(history.watches[23].watched_at, Some(day(2024, 1, 24)));
        // Started on no known day: both at its last change.
        let second_season = &history.watches[24..26];
        assert!(
            second_season
                .iter()
                .all(|w| w.season == Some(2)
                    && w.watched_at
                        == chrono::DateTime::from_timestamp(1_704_067_200, 0)
                            .map(|t| t.naive_utc()))
        );
        let solo = &history.watches[26];
        assert_eq!(
            solo.ids
                .tvdb,
            Some(389597)
        );
        assert_eq!(solo.watched_at, None);

        // A second import reuses the mappings.
        addon
            .import_history(&creds(None), &ctx())
            .await
            .unwrap();
        mappings.assert_hits(1);
    }

    /// A failed daily check keeps the copy in hand and is not tried again
    /// on every call until the next check is due.
    #[tokio::test]
    async fn a_failed_check_keeps_the_mappings_until_the_next_one() {
        let server = MockServer::start();
        let down = server.mock(|when, then| {
            when.path("/mappings.json");
            then.status(503);
        });
        let addon = addon(&server);
        *addon
            .mappings
            .lock()
            .await = Some(CachedMappings {
            mappings: Arc::new(
                Mappings::from_json(
                    mappings_json()
                        .to_string()
                        .as_bytes(),
                )
                .unwrap(),
            ),
            etag: None,
            next_check: Instant::now(),
        });

        for _ in 0..2 {
            assert!(
                !addon
                    .mappings()
                    .await
                    .unwrap()
                    .watched_episodes(113415, 1, Provider::Tmdb)
                    .is_empty()
            );
        }

        down.assert_hits(1);
    }

    #[tokio::test]
    async fn without_mappings_the_import_fails_instead_of_emptying_the_list() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .body_contains("MediaListCollection");
            then.status(200)
                .json_body(
                    json!({ "data": { "MediaListCollection": { "lists": [] } } }),
                );
        });
        server.mock(|when, then| {
            when.path("/mappings.json");
            then.status(503);
        });

        let err = addon(&server)
            .import_history(&creds(None), &ctx())
            .await
            .err()
            .unwrap();

        assert!(err.is_retryable(), "{err}");
    }

    /// Through the API: the pasted token connects, and the first import
    /// marks the library's episode of the mapped TMDB season played on the
    /// day AniList says the entry was started.
    #[tokio::test]
    async fn connecting_with_a_token_imports_the_list_into_the_library() {
        use crate::integration_test::{auth_header_with_token, authenticated_server};
        let (server, guard, token) = authenticated_server().await;
        let ctx = &guard.0;
        let episode = crate::integration_test::seed_episode_with(
            ctx,
            db::ExternalIds {
                tmdb: Some(95479),
                ..Default::default()
            },
        )
        .await;
        let anilist_api = MockServer::start();
        anilist_api.mock(|when, then| {
            when.method(POST)
                .body_contains("Viewer");
            then.status(200)
                .json_body(
                    json!({ "data": { "Viewer": { "id": 42, "name": "test" } } }),
                );
        });
        anilist_api.mock(|when, then| {
            when.method(POST)
                .body_contains("UPDATED_TIME_DESC");
            then.status(200)
                .json_body(json!({ "data": { "Page": { "mediaList": [{ "updatedAt": 1 }] } } }));
        });
        anilist_api.mock(|when, then| {
            when.method(POST)
                .body_contains("MediaListCollection");
            then.status(200)
                .json_body(json!({ "data": { "MediaListCollection": { "lists": [{ "entries": [
                    { "mediaId": 113415, "status": "CURRENT", "progress": 1, "repeat": 0,
                      "updatedAt": 1_704_067_200,
                      "startedAt": { "year": 2024, "month": 1, "day": 1 }, "completedAt": {},
                      "media": { "episodes": 24 } }
                ] }] } } }));
        });
        serve_mappings(&anilist_api);
        let addon_id = crate::integration_test::register_media_tracker(
            ctx,
            "AniList",
            Arc::new(addon(&anilist_api)),
        )
        .await
        .id;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();

        server
            .post(&format!(
                "/remux/users/{}/trackers/{addon_id}/token",
                user.id
            ))
            .add_header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(&auth_header_with_token(&token)).unwrap(),
            )
            .json(&json!({ "token": "at" }))
            .await
            .assert_status_ok();

        // The import runs in the background.
        let mut state = None;
        for _ in 0..100 {
            let s = db::UserMediaState::get_or_new(&ctx.db, &user, &episode)
                .await
                .unwrap();
            if s.play_count > 0 {
                state = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let state = state.expect("the mapped episode should be marked played");
        assert_eq!(
            state
                .played_at
                .map(|t| t.date()),
            chrono::NaiveDate::from_ymd_opt(2024, 1, 1)
        );
    }

    fn jjk(
        kind: db::MediaKind,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> MediaTrackerTarget {
        let show = MediaTrackerTarget {
            kind: db::MediaKind::Series,
            title: "Jujutsu Kaisen".into(),
            year: Some(2020),
            ids: db::ExternalIds {
                tmdb: Some(95479),
                ..Default::default()
            },
            series: None,
            season: None,
            episode: None,
            episodes: Vec::new(),
            part_of_tmdb_season: false,
            runtime_secs: None,
        };
        if kind == db::MediaKind::Series {
            return show;
        }
        // A season holds its episodes up to `episode`, all of them released.
        let episodes = match (kind.clone(), season, episode) {
            (db::MediaKind::Season, Some(s), Some(last)) => (1..=last)
                .map(|e| (s, e))
                .collect(),
            _ => Vec::new(),
        };
        MediaTrackerTarget {
            kind,
            title: "Episode".into(),
            ids: db::ExternalIds::default(),
            series: Some(Box::new(show)),
            season,
            episode,
            episodes,
            ..jjk(db::MediaKind::Series, None, None)
        }
    }

    /// AniList's answer for one anime and the user's entry for it.
    fn serve_entry(
        server: &MockServer,
        media_id: i64,
        episodes: i64,
        entry: serde_json::Value,
    ) -> httpmock::Mock<'_> {
        server.mock(|when, then| {
            when.method(POST)
                .body_contains("mediaListEntry")
                .body_contains(format!("\"id\":{media_id}"));
            then.status(200)
                .json_body(json!({ "data": { "Media": {
                    "id": media_id, "episodes": episodes, "mediaListEntry": entry
                } } }));
        })
    }

    fn saved() -> serde_json::Value {
        json!({ "data": { "SaveMediaListEntry": { "id": 1, "status": "CURRENT", "progress": 1 } } })
    }

    fn sends_no_status(req: &httpmock::prelude::HttpMockRequest) -> bool {
        let body: serde_json::Value = serde_json::from_slice(
            req.body
                .as_deref()
                .unwrap_or_default(),
        )
        .unwrap_or_default();
        body["variables"]
            .get("status")
            .is_none()
    }

    #[tokio::test]
    async fn a_finished_episode_raises_progress_and_revives_a_paused_entry() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(
            &server,
            145064,
            23,
            json!({ "status": "PAUSED", "progress": 3 }),
        );
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 145064, "progress": 6, "status": "CURRENT" } })
                        .to_string(),
                );
            then.status(200)
                .json_body(saved());
        });

        addon(&server)
            .on_event(
                &MediaTrackerEvent::PlaybackStop {
                    position_ticks: 0,
                    played: true,
                },
                &jjk(db::MediaKind::Episode, Some(2), Some(6)),
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();

        save.assert();
    }

    #[tokio::test]
    async fn progress_never_goes_down_and_finished_entries_are_left_alone() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(
            &server,
            145064,
            23,
            json!({ "status": "CURRENT", "progress": 10 }),
        );
        serve_entry(
            &server,
            113415,
            24,
            json!({ "status": "COMPLETED", "progress": 24 }),
        );
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry");
            then.status(200)
                .json_body(saved());
        });
        let addon = addon(&server);

        for target in [
            jjk(db::MediaKind::Episode, Some(2), Some(6)),
            jjk(db::MediaKind::Episode, Some(1), Some(5)),
        ] {
            addon
                .on_event(
                    &MediaTrackerEvent::MarkPlayed,
                    &target,
                    &creds(None),
                    &ctx(),
                )
                .await
                .unwrap();
        }
        // An abandoned playback is not a watch: nothing is asked at all.
        addon
            .on_event(
                &MediaTrackerEvent::PlaybackStop {
                    position_ticks: 0,
                    played: false,
                },
                &jjk(db::MediaKind::Episode, Some(2), Some(20)),
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();

        save.assert_hits(0);
    }

    /// A rewatch counts on like a first watch, with its status kept.
    #[tokio::test]
    async fn a_rewatch_counts_on() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(
            &server,
            113415,
            24,
            json!({ "status": "REPEATING", "progress": 2 }),
        );
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 113415, "progress": 5 } })
                        .to_string(),
                )
                .matches(sends_no_status);
            then.status(200)
                .json_body(saved());
        });

        addon(&server)
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &jjk(db::MediaKind::Episode, Some(1), Some(5)),
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();

        save.assert_hits(1);
    }

    /// Two played episodes of one entry are sent one after the other, so
    /// the second reads what the first wrote.
    #[tokio::test]
    async fn events_read_and_write_one_at_a_time() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(
            &server,
            145064,
            23,
            json!({ "status": "CURRENT", "progress": 0 }),
        );
        server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry");
            then.status(200)
                .delay(Duration::from_millis(300))
                .json_body(saved());
        });
        let addon = addon(&server);
        let creds = creds(None);
        // Warm the mappings so only the pushes are timed.
        addon
            .mappings()
            .await
            .unwrap();
        let (five, eight) = (
            jjk(db::MediaKind::Episode, Some(2), Some(5)),
            jjk(db::MediaKind::Episode, Some(2), Some(8)),
        );

        let tctx = ctx();
        let started = Instant::now();
        let (a, b) = tokio::join!(
            addon.on_event(&MediaTrackerEvent::MarkPlayed, &five, &creds, &tctx),
            addon.on_event(&MediaTrackerEvent::MarkPlayed, &eight, &creds, &tctx),
        );

        a.unwrap();
        b.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(600));
    }

    /// An entry AniList does not know fails the event, but the season's
    /// other entries are still raised.
    #[tokio::test]
    async fn one_unknown_entry_does_not_hold_back_the_others() {
        let server = MockServer::start();
        serve_mappings(&server);
        server.mock(|when, then| {
            when.method(POST)
                .body_contains("mediaListEntry")
                .body_contains("\"id\":21355");
            then.status(200)
                .json_body(json!({
                    "data": { "Media": null },
                    "errors": [{ "message": "Not Found.", "status": 404 }]
                }));
        });
        serve_entry(&server, 108632, 13, json!(null));
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 108632, "progress": 13 } })
                        .to_string(),
                );
            then.status(200)
                .json_body(saved());
        });
        // Re:ZERO's first two entries, as a library numbering like TMDB
        // holds them in one 38-episode season.
        let mut season = rezero(1, 38);
        season.kind = db::MediaKind::Season;
        season.episodes = (1..=38)
            .map(|e| (1, e))
            .collect();

        let err = addon(&server)
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &season,
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap_err();

        assert!(!err.is_retryable());
        save.assert_hits(1);
    }

    /// A whole season takes each entry in it to its last episode, capped at
    /// what AniList counts. AniList starts a new entry as watching whatever
    /// its progress, so one watched to its end is sent as completed.
    #[tokio::test]
    async fn a_played_season_or_series_sets_each_entry_to_its_last_episode() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(&server, 113415, 12, json!(null));
        serve_entry(
            &server,
            145064,
            23,
            json!({ "status": "PLANNING", "progress": 0 }),
        );
        let first = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 113415, "progress": 12, "status": "COMPLETED" } })
                        .to_string(),
                );
            then.status(200)
                .json_body(saved());
        });
        let second = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 145064, "progress": 23, "status": "CURRENT" } })
                        .to_string(),
                );
            then.status(200)
                .json_body(saved());
        });
        let addon = addon(&server);

        addon
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &jjk(db::MediaKind::Season, Some(1), Some(24)),
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();
        first.assert_hits(1);
        second.assert_hits(0);

        // The whole series: its released episodes, season by season.
        let mut series = jjk(db::MediaKind::Series, None, None);
        series.episodes = (1..=24)
            .map(|e| (1, e))
            .chain((1..=23).map(|e| (2, e)))
            .collect();
        addon
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &series,
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();
        second.assert_hits(1);
    }

    /// A season still airing goes as far as its released episodes: progress
    /// stops there and the entry is not completed.
    #[tokio::test]
    async fn a_season_still_airing_sends_only_its_released_episodes() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(&server, 145064, 23, json!(null));
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 145064, "progress": 5 } })
                        .to_string(),
                )
                .matches(sends_no_status);
            then.status(200)
                .json_body(saved());
        });
        // Season 2 has 23 episodes listed, 5 of them released.
        let mut season = jjk(db::MediaKind::Season, Some(2), Some(5));
        season.episodes = (1..=5)
            .map(|e| (2, e))
            .collect();

        addon(&server)
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &season,
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();

        save.assert_hits(1);
    }

    /// Each user has a lock of their own: one user's push waiting does not
    /// hold up another user's.
    #[tokio::test]
    async fn one_users_push_does_not_wait_for_anothers() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(
            &server,
            113415,
            24,
            json!({ "status": "CURRENT", "progress": 1 }),
        );
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry");
            then.status(200)
                .json_body(saved());
        });
        let addon = addon(&server);
        let other_user = AniListCredentials {
            access_token: "other".into(),
            user_id: 43,
            expires_at: None,
        }
        .store();
        // User 42 is in the middle of a push.
        let held = Arc::clone(
            addon
                .pushing
                .lock()
                .await
                .entry(42)
                .or_default(),
        );
        let _busy = held
            .lock()
            .await;

        tokio::time::timeout(
            Duration::from_secs(5),
            addon.on_event(
                &MediaTrackerEvent::MarkPlayed,
                &jjk(db::MediaKind::Episode, Some(1), Some(2)),
                &other_user,
                &ctx(),
            ),
        )
        .await
        .expect("another user's push must not wait")
        .unwrap();

        save.assert_hits(1);
    }

    /// A season cut out of a longer TMDB season reaches only the entries of
    /// its own run: Re:ZERO's second season, TMDB's S1E26-38, is the second
    /// entry alone, where all of TMDB's season 1 would be both.
    #[test]
    fn a_cut_season_reaches_only_the_entries_of_its_run() {
        let mappings = Mappings::from_json(
            mappings_json()
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        let mut whole = rezero(1, 38);
        whole.kind = db::MediaKind::Season;
        whole.episodes = (1..=38)
            .map(|e| (1, e))
            .collect();
        let cut = MediaTrackerTarget {
            episodes: (26..=38)
                .map(|e| (1, e))
                .collect(),
            part_of_tmdb_season: true,
            ..whole.clone()
        };

        assert_eq!(
            played_entries(&mappings, &whole),
            [(21355, 25), (108632, 13)]
        );
        assert_eq!(played_entries(&mappings, &cut), [(108632, 13)]);
    }

    /// Re:ZERO's second season, episode 5, as TMDB numbers it: season 1,
    /// episode 30.
    fn rezero(season: i64, episode: i64) -> MediaTrackerTarget {
        let mut target = jjk(db::MediaKind::Episode, Some(season), Some(episode));
        let series = target
            .series
            .as_mut()
            .unwrap();
        series.title = "Re:ZERO".into();
        series.ids = db::ExternalIds {
            tmdb: Some(65942),
            tvdb: Some(305089),
            ..Default::default()
        };
        target
    }

    #[tokio::test]
    async fn an_episode_is_looked_up_by_its_tmdb_numbers() {
        let server = MockServer::start();
        serve_mappings(&server);
        serve_entry(&server, 108632, 13, json!(null));
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 108632, "progress": 5 } })
                        .to_string(),
                );
            then.status(200)
                .json_body(saved());
        });

        addon(&server)
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &rezero(1, 30),
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();

        save.assert_hits(1);
    }

    /// TVDB's numbering is not consulted: Bleach's TMDB season 2 is
    /// Thousand-Year Blood War, while TVDB's season 2 is the original run.
    #[tokio::test]
    async fn tvdb_numbering_is_not_guessed() {
        let server = MockServer::start();
        serve_these_mappings(
            &server,
            json!({
                "$meta": { "schema_version": "3.0.3" },
                "anilist:269": { "tvdb_show:74796:s2": { "21-41": "1-21" } },
                "anilist:116674": {
                    "tmdb_show:30984:s2": { "1-13": "1-13" },
                    "tvdb_show:74796:s17": { "1-13": "1-13" }
                }
            }),
        );
        serve_entry(&server, 116674, 13, json!(null));
        let save = server.mock(|when, then| {
            when.method(POST)
                .body_contains("SaveMediaListEntry")
                .json_body_partial(
                    json!({ "variables": { "mediaId": 116674, "progress": 1 } })
                        .to_string(),
                );
            then.status(200)
                .json_body(saved());
        });
        let mut bleach = jjk(db::MediaKind::Episode, Some(2), Some(1));
        bleach
            .series
            .as_mut()
            .unwrap()
            .ids = db::ExternalIds {
            tmdb: Some(30984),
            tvdb: Some(74796),
            ..Default::default()
        };

        addon(&server)
            .on_event(
                &MediaTrackerEvent::MarkPlayed,
                &bleach,
                &creds(None),
                &ctx(),
            )
            .await
            .unwrap();

        save.assert_hits(1);
    }

    #[test]
    fn episodes_are_spread_from_start_to_end_and_never_in_the_future() {
        let completed = entry(json!({
            "mediaId": 1, "status": "COMPLETED", "progress": 3, "updatedAt": null,
            "startedAt": { "year": 2024, "month": 1, "day": 1 },
            "completedAt": { "year": 2024, "month": 1, "day": 3 }
        }));
        let now = day(2030, 1, 1);
        assert_eq!(watched_at(&completed, 1, 3, now), Some(day(2024, 1, 1)));
        assert_eq!(watched_at(&completed, 2, 3, now), Some(day(2024, 1, 2)));
        assert_eq!(watched_at(&completed, 3, 3, now), Some(day(2024, 1, 3)));
        assert_eq!(
            watched_at(&completed, 3, 3, day(2024, 1, 2)),
            Some(day(2024, 1, 2))
        );

        let no_start = entry(json!({
            "mediaId": 1, "status": "COMPLETED", "progress": 3, "updatedAt": null,
            "completedAt": { "year": 2024, "month": 1, "day": 3 }
        }));
        assert_eq!(watched_at(&no_start, 1, 3, now), Some(day(2024, 1, 3)));

        let unknown = entry(
            json!({ "mediaId": 1, "status": "PAUSED", "progress": 3, "updatedAt": null }),
        );
        assert_eq!(watched_at(&unknown, 1, 3, now), None);
    }

    #[test]
    fn a_rewatch_counts_the_whole_anime_as_watched() {
        let rewatch = entry(json!({
            "mediaId": 1, "status": "REPEATING", "progress": 2, "updatedAt": null,
            "media": { "episodes": 24 }
        }));
        assert_eq!(watched_progress(&rewatch), 24);
        let current = entry(json!({
            "mediaId": 1, "status": "CURRENT", "progress": 2, "updatedAt": null,
            "media": { "episodes": 24 }
        }));
        assert_eq!(watched_progress(&current), 2);
    }
}
