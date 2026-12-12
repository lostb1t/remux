//! Media tracker capability: syncing a user's watch activity with an external
//! service (Trakt, Yamtrack). Unlike other capabilities this is per-user —
//! the operator configures the addon, each user connects it separately.

use crate::db;
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

use super::AddonKind;
use async_trait::async_trait;

/// Split by what the dispatcher should do next, not by cause.
#[derive(Debug)]
pub enum MediaTrackerError {
    /// Rate limited, 5xx, network. `retry_after` is a provider hint; the
    /// dispatcher waits the longer of it and its own backoff.
    Retryable {
        message: String,
        retry_after: Option<Duration>,
    },
    /// `reauth_required` drives the Reconnect prompt in the UI.
    Permanent {
        message: String,
        reauth_required: bool,
    },
}

impl MediaTrackerError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self::Retryable {
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn retry_after(message: impl Into<String>, after: Duration) -> Self {
        Self::Retryable {
            message: message.into(),
            retry_after: Some(after),
        }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self::Permanent {
            message: message.into(),
            reauth_required: false,
        }
    }

    pub fn reauth(message: impl Into<String>) -> Self {
        Self::Permanent {
            message: message.into(),
            reauth_required: true,
        }
    }

    /// Backstop for a capability the provider never declared. Core gates on
    /// `MediaTrackerCapabilities` first, so this firing means the two disagree.
    pub fn unsupported(what: &str) -> Self {
        Self::permanent(format!("provider does not support {what}"))
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable { .. })
    }

    pub fn requires_reauth(&self) -> bool {
        matches!(
            self,
            Self::Permanent {
                reauth_required: true,
                ..
            }
        )
    }
}

impl std::fmt::Display for MediaTrackerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable {
                message,
                retry_after: Some(after),
            } => {
                write!(f, "{message} (retry after {}s)", after.as_secs())
            }
            Self::Retryable { message, .. } => write!(f, "{message}"),
            Self::Permanent {
                message,
                reauth_required: true,
            } => {
                write!(f, "{message} (reconnect required)")
            }
            Self::Permanent { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for MediaTrackerError {}

pub type MediaTrackerResult<T> = std::result::Result<T, MediaTrackerError>;

/// Unit a per-user event filter is expressed in. Serialised into
/// `user_media_trackers.event_filters`, so renaming a variant is a migration.
pub use remux_sdks::remux::MediaTrackerEventKind;

/// One thing that happened to one item, for one user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MediaTrackerEvent {
    PlaybackStart {
        position_ticks: i64,
    },
    /// Sent only when playback pauses or resumes, never for plain progress.
    PlaybackProgress {
        position_ticks: i64,
        is_paused: bool,
    },
    PlaybackStop {
        position_ticks: i64,
        /// Passed the watched threshold. Providers scrobble a finish
        /// differently from an abandon.
        played: bool,
    },
    MarkPlayed,
    MarkUnplayed,
    MarkFavorite,
    UnmarkFavorite,
    Rating {
        /// The user's own 0-10 rating, or `None` when they cleared it.
        /// Providers using a different scale rescale on the way out.
        rating: Option<f32>,
    },
}

impl MediaTrackerEvent {
    pub fn kind(&self) -> MediaTrackerEventKind {
        match self {
            Self::PlaybackStart { .. } => MediaTrackerEventKind::PlaybackStart,
            Self::PlaybackProgress { .. } => MediaTrackerEventKind::PlaybackProgress,
            Self::PlaybackStop { .. } => MediaTrackerEventKind::PlaybackStop,
            Self::MarkPlayed => MediaTrackerEventKind::MarkPlayed,
            Self::MarkUnplayed => MediaTrackerEventKind::MarkUnplayed,
            Self::MarkFavorite => MediaTrackerEventKind::MarkFavorite,
            Self::UnmarkFavorite => MediaTrackerEventKind::UnmarkFavorite,
            Self::Rating { .. } => MediaTrackerEventKind::Rating,
        }
    }

    pub fn position_ticks(&self) -> Option<i64> {
        match self {
            Self::PlaybackStart { position_ticks }
            | Self::PlaybackProgress { position_ticks, .. }
            | Self::PlaybackStop { position_ticks, .. } => Some(*position_ticks),
            Self::MarkPlayed
            | Self::MarkUnplayed
            | Self::MarkFavorite
            | Self::UnmarkFavorite
            | Self::Rating { .. } => None,
        }
    }
}

/// A media item resolved into what a provider needs to identify it remotely.
/// Core walks to the series via `Media::get_ancestors` once so addons never
/// need a DB handle. No `Default`: there is no meaningful default `MediaKind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaTrackerTarget {
    pub kind: db::MediaKind,
    pub title: String,
    pub year: Option<i32>,
    pub ids: db::ExternalIds,
    /// Set for episodes: the parent series' title, year and ids.
    pub series: Option<Box<MediaTrackerTarget>>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// Seconds, when known. Providers that track progress as a percentage
    /// need it to turn a position into one.
    pub runtime_secs: Option<i64>,
}

/// Whether any id here is one a media tracker could key on. `ExternalIds`
/// also carries Deezer, IPTV and Stremio ids, which identify nothing to them.
fn has_media_tracker_ids(ids: &db::ExternalIds) -> bool {
    ids.imdb
        .is_some()
        || ids
            .tmdb
            .is_some()
        || ids
            .tvdb
            .is_some()
        || ids
            .kitsu
            .is_some()
}

impl MediaTrackerTarget {
    /// Whether a provider could find this item at all. An episode counts when
    /// its series does, since every service can key on the show plus season
    /// and episode numbers.
    pub fn is_matchable(&self) -> bool {
        has_media_tracker_ids(&self.ids)
            || self
                .series
                .as_ref()
                .is_some_and(|s| has_media_tracker_ids(&s.ids))
    }
}

/// Opaque to core: a static webhook token and an OAuth triple look the same.
pub type MediaTrackerCredentials = remux_utils::Secret<serde_json::Value>;

/// Drives which connect UI the dashboard renders, without it knowing the
/// provider.
pub use remux_sdks::remux::TrackerAuthFlow as AuthFlow;

#[derive(Debug, Clone)]
pub struct DeviceAuthStart {
    pub verification_url: String,
    pub user_code: String,
    /// Opaque handle for `poll_device_auth`.
    pub poll_token: String,
    /// Providers reject polling faster than this.
    pub interval: Duration,
    pub expires_in: Duration,
}

#[derive(Debug, Clone)]
pub enum DeviceAuthPoll {
    Pending,
    Approved(MediaTrackerCredentials),
    /// Declined or expired. Start over.
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncDirection {
    #[default]
    None,
    /// Remux to provider.
    Push,
    /// Provider to remux.
    Pull,
    Both,
}

impl SyncDirection {
    pub fn pushes(self) -> bool {
        matches!(self, Self::Push | Self::Both)
    }

    pub fn pulls(self) -> bool {
        matches!(self, Self::Pull | Self::Both)
    }
}

/// Static, no-I/O declaration of what a provider can do. Core reads these to
/// decide what to offer and what to call, so it never matches on provider id.
#[derive(Debug, Clone)]
pub struct MediaTrackerCapabilities {
    pub auth_flow: AuthFlow,
    /// `Token` only. Reuses the addon option schema so the dashboard
    /// renders it with the same generic form code as addon settings.
    pub connect_fields: Vec<remux_sdks::remux::AddonOption>,
    pub supported_events: Vec<MediaTrackerEventKind>,
    /// Must be a subset of `supported_events`.
    pub default_event_filter: Vec<MediaTrackerEventKind>,
    pub history_import: bool,
    /// Partial playback positions, carried on `RemoteWatch::position_ticks` by
    /// `import_history` and `pull_changes` rather than by a method of its own.
    pub progress_import: bool,
    pub watch_state_sync: SyncDirection,
    pub favorites: SyncDirection,
    /// Personal 0-10 ratings. Separate from `favorites` because a provider can
    /// take one without the other.
    pub ratings: SyncDirection,
    pub watchlist: SyncDirection,
    /// Can hold a finished watch back and check what the provider already has
    /// before sending it: `already_reported` and `push_watch`.
    pub deferred_push: bool,
}

impl Default for MediaTrackerCapabilities {
    /// Providers opt in, so a new capability never silently turns on for an
    /// existing addon.
    fn default() -> Self {
        Self {
            auth_flow: AuthFlow::Token,
            connect_fields: Vec::new(),
            supported_events: Vec::new(),
            default_event_filter: Vec::new(),
            history_import: false,
            progress_import: false,
            watch_state_sync: SyncDirection::None,
            favorites: SyncDirection::None,
            ratings: SyncDirection::None,
            watchlist: SyncDirection::None,
            deferred_push: false,
        }
    }
}

impl MediaTrackerCapabilities {
    pub fn supports(&self, kind: MediaTrackerEventKind) -> bool {
        self.supported_events
            .contains(&kind)
    }
}

/// Per-call context. No DB handle, matching `MetricsCtx`.
#[derive(Clone)]
pub struct MediaTrackerCtx {
    pub config: Arc<crate::Config>,
}

/// One external media tracker. Bulk-sync methods default to `unsupported`
/// so a provider implements only what its capabilities advertise.
#[async_trait]
pub trait MediaTrackerAddon: AddonKind + Send + Sync {
    /// Must be cheap and do no I/O — called while rendering pages.
    fn capabilities(&self) -> MediaTrackerCapabilities;

    /// Should hit the provider so a bad token is rejected while the user is
    /// still on the form, not later as a failed scrobble.
    async fn connect_with_token(
        &self,
        _fields: &serde_json::Value,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<MediaTrackerCredentials> {
        Err(MediaTrackerError::unsupported("token authentication"))
    }

    async fn begin_device_auth(
        &self,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<DeviceAuthStart> {
        Err(MediaTrackerError::unsupported("device-code authentication"))
    }

    async fn poll_device_auth(
        &self,
        _poll_token: &str,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<DeviceAuthPoll> {
        Err(MediaTrackerError::unsupported("device-code authentication"))
    }

    async fn complete_redirect_auth(
        &self,
        _code: &str,
        _redirect_uri: &str,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<MediaTrackerCredentials> {
        Err(MediaTrackerError::unsupported("redirect authentication"))
    }

    /// Default suits providers whose credentials do not expire.
    async fn refresh(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<MediaTrackerCredentials> {
        Ok(creds.clone())
    }

    /// Backs the connection health indicator. Should be cheap.
    async fn verify(
        &self,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        Ok(())
    }

    /// Core deletes its row regardless: disconnecting must succeed locally
    /// even when the provider is down.
    async fn disconnect(
        &self,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        Ok(())
    }

    async fn on_event(
        &self,
        event: &MediaTrackerEvent,
        target: &MediaTrackerTarget,
        creds: &MediaTrackerCredentials,
        ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()>;

    /// Whether the provider already has a play of the item from `since` on,
    /// from any app. Backs the per-connection deferred push, so it should read
    /// only that item's window. Needs `deferred_push`.
    async fn already_reported(
        &self,
        _target: &MediaTrackerTarget,
        _since: chrono::DateTime<chrono::Utc>,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<bool> {
        Err(MediaTrackerError::unsupported("deferred push"))
    }

    /// Whether the provider already has a paused playback of the item from
    /// `since` on, from any app. Needs `deferred_push`.
    async fn already_paused(
        &self,
        _target: &MediaTrackerTarget,
        _since: chrono::DateTime<chrono::Utc>,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<bool> {
        Err(MediaTrackerError::unsupported("deferred push"))
    }

    /// Adds one finished watch at the time it happened, not the time it is
    /// sent. Needs `deferred_push`.
    async fn push_watch(
        &self,
        _target: &MediaTrackerTarget,
        _watched_at: chrono::DateTime<chrono::Utc>,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        Err(MediaTrackerError::unsupported("deferred push"))
    }

    async fn import_history(
        &self,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<RemoteHistory> {
        Err(MediaTrackerError::unsupported("history import"))
    }

    /// A cheap token that changes whenever anything `import_history` reads
    /// changes, so a scheduled import can skip a user with nothing new. `None`
    /// when the provider offers no such thing, which means always import.
    async fn activity_marker(
        &self,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Option<String>> {
        Ok(None)
    }

    /// `None` for a full sweep.
    async fn pull_changes(
        &self,
        _since: Option<chrono::NaiveDateTime>,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Vec<RemoteWatch>> {
        Err(MediaTrackerError::unsupported("external change sync"))
    }

    async fn pull_watchlist(
        &self,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Vec<db::ExternalIds>> {
        Err(MediaTrackerError::unsupported("watchlist sync"))
    }

    async fn push_watchlist(
        &self,
        _target: &MediaTrackerTarget,
        _add: bool,
        _creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        Err(MediaTrackerError::unsupported("watchlist sync"))
    }
}

/// What `import_history` read from a provider.
#[derive(Debug, Clone, Default)]
pub struct RemoteHistory {
    pub watches: Vec<RemoteWatch>,
    /// Whether `watches` is everything the provider has. `false` when the
    /// read stopped early (a page cap, say): such a list can still add
    /// watched state, but an item missing from it says nothing.
    pub complete: bool,
}

/// One item's user data read back from a provider, by `import_history` and
/// `pull_changes`.
#[derive(Debug, Clone)]
pub struct RemoteWatch {
    pub ids: db::ExternalIds,
    /// The provider's own id for the movie, or for the series of an
    /// episode, when it has one. It names the item on the provider however
    /// the item matches the library.
    pub provider_id: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub watched: bool,
    /// Present only when the provider reports partial progress.
    pub position_ticks: Option<i64>,
    pub watched_at: Option<chrono::NaiveDateTime>,
    /// `None` when the provider does not report favourites. Without this a
    /// provider could declare `favorites: Pull` that core had no way to act on.
    pub favorite: Option<bool>,
    /// The remote 0-10 rating, `None` when the provider does not report one.
    /// Same reasoning as `favorite`: `ratings: Pull` needs somewhere to land.
    pub rating: Option<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_and_permanent_are_distinguishable() {
        assert!(MediaTrackerError::retryable("boom").is_retryable());
        assert!(!MediaTrackerError::permanent("nope").is_retryable());
        assert!(!MediaTrackerError::reauth("bad token").is_retryable());
    }

    #[test]
    fn only_reauth_errors_ask_the_user_to_reconnect() {
        assert!(MediaTrackerError::reauth("401").requires_reauth());
        assert!(!MediaTrackerError::permanent("400 bad request").requires_reauth());
        assert!(!MediaTrackerError::retryable("timeout").requires_reauth());
    }

    #[test]
    fn unsupported_is_permanent_and_never_retried() {
        let err = MediaTrackerError::unsupported("watchlist sync");
        assert!(!err.is_retryable());
        assert!(!err.requires_reauth());
        assert!(
            err.to_string()
                .contains("watchlist sync")
        );
    }

    #[test]
    fn retry_after_is_carried_and_shown() {
        let err = MediaTrackerError::retry_after("429", Duration::from_secs(30));
        match &err {
            MediaTrackerError::Retryable {
                retry_after: Some(d),
                ..
            } => assert_eq!(d.as_secs(), 30),
            other => panic!("expected a retry-after hint, got {other:?}"),
        }
        assert!(
            err.to_string()
                .contains("30")
        );
    }

    /// Filters are stored as strings; a variant that does not round-trip would
    /// silently drop a user's filter on reload.
    #[test]
    fn event_kinds_round_trip_through_their_string_form() {
        for kind in [
            MediaTrackerEventKind::PlaybackStart,
            MediaTrackerEventKind::PlaybackProgress,
            MediaTrackerEventKind::PlaybackStop,
            MediaTrackerEventKind::MarkPlayed,
            MediaTrackerEventKind::MarkUnplayed,
            MediaTrackerEventKind::MarkFavorite,
            MediaTrackerEventKind::UnmarkFavorite,
            MediaTrackerEventKind::Rating,
        ] {
            let s = kind.to_string();
            assert_eq!(
                s.parse::<MediaTrackerEventKind>()
                    .unwrap(),
                kind
            );
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(
                serde_json::from_str::<MediaTrackerEventKind>(&json).unwrap(),
                kind
            );
            // serde and strum must agree, or a filter written by the API would
            // not match one read by the dispatcher.
            assert_eq!(json, format!("\"{s}\""));
        }
    }

    #[test]
    fn every_event_reports_its_own_kind() {
        let cases = [
            (
                MediaTrackerEvent::PlaybackStart { position_ticks: 0 },
                MediaTrackerEventKind::PlaybackStart,
            ),
            (
                MediaTrackerEvent::PlaybackProgress {
                    position_ticks: 1,
                    is_paused: true,
                },
                MediaTrackerEventKind::PlaybackProgress,
            ),
            (
                MediaTrackerEvent::PlaybackStop {
                    position_ticks: 2,
                    played: true,
                },
                MediaTrackerEventKind::PlaybackStop,
            ),
            (
                MediaTrackerEvent::MarkPlayed,
                MediaTrackerEventKind::MarkPlayed,
            ),
            (
                MediaTrackerEvent::MarkUnplayed,
                MediaTrackerEventKind::MarkUnplayed,
            ),
            (
                MediaTrackerEvent::MarkFavorite,
                MediaTrackerEventKind::MarkFavorite,
            ),
            (
                MediaTrackerEvent::UnmarkFavorite,
                MediaTrackerEventKind::UnmarkFavorite,
            ),
            (
                MediaTrackerEvent::Rating { rating: Some(7.0) },
                MediaTrackerEventKind::Rating,
            ),
            (
                MediaTrackerEvent::Rating { rating: None },
                MediaTrackerEventKind::Rating,
            ),
        ];
        for (event, want) in cases {
            assert_eq!(event.kind(), want, "wrong kind for {event:?}");
        }
    }

    #[test]
    fn only_playback_events_carry_a_position() {
        assert_eq!(
            MediaTrackerEvent::PlaybackStop {
                position_ticks: 99,
                played: false,
            }
            .position_ticks(),
            Some(99)
        );
        assert_eq!(MediaTrackerEvent::MarkPlayed.position_ticks(), None);
        assert_eq!(MediaTrackerEvent::MarkFavorite.position_ticks(), None);
        assert_eq!(MediaTrackerEvent::UnmarkFavorite.position_ticks(), None);
        assert_eq!(
            MediaTrackerEvent::Rating { rating: Some(7.0) }.position_ticks(),
            None
        );
    }

    fn target(kind: db::MediaKind, ids: db::ExternalIds) -> MediaTrackerTarget {
        MediaTrackerTarget {
            kind,
            title: "Heat".into(),
            year: None,
            ids,
            series: None,
            season: None,
            episode: None,
            runtime_secs: None,
        }
    }

    #[test]
    fn an_item_is_matchable_on_any_id_a_service_reads() {
        assert!(
            !target(db::MediaKind::Movie, db::ExternalIds::default()).is_matchable()
        );
        for ids in [
            db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt123".to_string()).ok(),
                ..Default::default()
            },
            db::ExternalIds {
                tmdb: Some(603),
                ..Default::default()
            },
            db::ExternalIds {
                tvdb: Some(1),
                ..Default::default()
            },
            db::ExternalIds {
                kitsu: Some(1),
                ..Default::default()
            },
        ] {
            assert!(target(db::MediaKind::Movie, ids).is_matchable());
        }
    }

    /// An episode is keyed on its show, so one carrying no ids of its own is
    /// still worth delivering.
    #[test]
    fn an_episode_is_matchable_through_its_series() {
        let mut episode = target(db::MediaKind::Episode, db::ExternalIds::default());
        assert!(!episode.is_matchable());

        episode.series = Some(Box::new(target(
            db::MediaKind::Series,
            db::ExternalIds {
                tvdb: Some(79126),
                ..Default::default()
            },
        )));
        assert!(episode.is_matchable());
    }

    /// A music id identifies nothing to a media tracker, so it must not
    /// stand in for one.
    #[test]
    fn a_non_tracking_id_does_not_make_an_item_matchable() {
        assert!(
            !target(
                db::MediaKind::Movie,
                db::ExternalIds {
                    deezer_album: Some(1),
                    ..Default::default()
                }
            )
            .is_matchable()
        );
    }

    #[test]
    fn sync_direction_resolves_both_ways() {
        assert!(!SyncDirection::None.pushes() && !SyncDirection::None.pulls());
        assert!(SyncDirection::Push.pushes() && !SyncDirection::Push.pulls());
        assert!(!SyncDirection::Pull.pushes() && SyncDirection::Pull.pulls());
        assert!(SyncDirection::Both.pushes() && SyncDirection::Both.pulls());
    }

    /// A provider that forgets to declare an event should send nothing.
    #[test]
    fn default_capabilities_grant_nothing() {
        let caps = MediaTrackerCapabilities::default();
        assert!(
            caps.supported_events
                .is_empty()
        );
        assert!(!caps.history_import);
        assert!(!caps.progress_import);
        assert_eq!(caps.watch_state_sync, SyncDirection::None);
        assert_eq!(caps.favorites, SyncDirection::None);
        assert_eq!(caps.ratings, SyncDirection::None);
        assert_eq!(caps.watchlist, SyncDirection::None);
        assert!(!caps.supports(MediaTrackerEventKind::PlaybackStop));
    }

    /// A provider declaring `favorites: Pull` needs somewhere to put one, and a
    /// favourite is independent of watched state.
    #[test]
    fn remote_user_data_can_carry_a_favourite_on_its_own() {
        let watch = RemoteWatch {
            provider_id: None,
            ids: db::ExternalIds {
                tmdb: Some(603),
                ..Default::default()
            },
            season: None,
            episode: None,
            watched: false,
            position_ticks: None,
            watched_at: None,
            favorite: Some(true),
            rating: None,
        };
        assert_eq!(watch.favorite, Some(true));
        assert!(!watch.watched);
    }

    /// Same reasoning for `ratings: Pull`: a rating is independent of both
    /// watched state and favourite, so it has to survive on its own.
    #[test]
    fn remote_user_data_can_carry_a_rating_on_its_own() {
        let watch = RemoteWatch {
            provider_id: None,
            ids: db::ExternalIds {
                tmdb: Some(603),
                ..Default::default()
            },
            season: None,
            episode: None,
            watched: false,
            position_ticks: None,
            watched_at: None,
            favorite: None,
            rating: Some(7.0),
        };
        assert_eq!(watch.rating, Some(7.0));
        assert_eq!(watch.favorite, None);
        assert!(!watch.watched);
    }
}
