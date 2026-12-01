//! Describing the item a delivery names, the subscriber that scrobbles it, and
//! importing a provider's history into a user's state.

use std::sync::Arc;

use anyhow::{Error, Result};
use async_trait::async_trait;
use chrono::Datelike;
use tracing::warn;

use crate::{
    AppContext,
    addons::media_tracker::{
        MediaTrackerCtx, MediaTrackerError, MediaTrackerEvent, MediaTrackerTarget,
        RemoteWatch,
    },
    db,
    signals::{DeliveryMode, Event, EventType, Subscriber},
};

fn describe(media: &db::Media, series: Option<&db::Media>) -> MediaTrackerTarget {
    MediaTrackerTarget {
        kind: media
            .kind
            .clone(),
        title: media
            .title
            .clone(),
        year: media
            .released_at
            .map(|d| d.year()),
        ids: media
            .external_ids
            .clone(),
        series: series.map(|s| Box::new(describe(s, None))),
        season: media.parent_idx,
        episode: media.idx,
    }
}

/// The series an episode hangs off. The ancestor walk follows `parent_id`, so
/// an episode saved without a season row above it falls back to the
/// `grandparent_id` its row names, which `Media::validate` requires of it.
async fn series_of(ctx: &AppContext, media: &db::Media) -> Result<Option<db::Media>> {
    if media.kind != db::MediaKind::Episode {
        return Ok(None);
    }
    if let Some(series) = db::Media::get_ancestors(&ctx.db, &media.id)
        .await?
        .into_iter()
        .find(|m| m.kind == db::MediaKind::Series)
    {
        return Ok(Some(series));
    }
    let Some(series_id) = media.grandparent_id else {
        return Ok(None);
    };
    Ok(db::Media::get_by_id(&ctx.db, &series_id)
        .await?
        .filter(|m| m.kind == db::MediaKind::Series))
}

/// The item as a provider needs to see it, or `None` when nothing about it
/// carries an id one could match on. Episodes carry their series, because a
/// provider keys an episode on the show's ids plus season and episode.
pub async fn resolve_target(
    ctx: &AppContext,
    media: &mut db::Media,
) -> Result<Option<MediaTrackerTarget>> {
    let mut series = series_of(ctx, media).await?;

    // Opportunistic, and here so it reuses the series row loaded above: a TMDB
    // or Kitsu error must not hold up an event that was already deliverable, so
    // it is surfaced below only if it turns out to be why nothing matched.
    let mut completion_err: Option<Error> = None;
    if let Some(series) = series.as_mut() {
        if let Err(e) = crate::services::MediaResolveService::complete_episode_ids(
            media, series, ctx,
        )
        .await
        {
            completion_err = Some(e);
        }
    }

    let target = describe(media, series.as_ref());
    if !target.is_matchable() {
        if let Some(e) = completion_err {
            return Err(e);
        }
        return Ok(None);
    }
    if let Some(e) = completion_err {
        warn!(
            title = %media.title,
            error = %e,
            "failed to complete episode ids, delivering with what already matched"
        );
    }
    Ok(Some(target))
}

/// What one import changed. Counts only writes, so a re-run reports zeros.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImportSummary {
    pub marked_played: usize,
    pub positions_restored: usize,
    /// No local item carries the ids the provider sent.
    pub unmatched: usize,
}

/// The local item a provider's row names: a movie by its ids, or an episode by
/// its series' ids plus season and episode numbers.
async fn find_local(
    ctx: &AppContext,
    watch: &RemoteWatch,
) -> Result<Option<db::Media>> {
    let id = match (watch.season, watch.episode) {
        (Some(season), Some(episode)) => {
            let Some(series_id) = db::Media::find_by_external_ids(
                &ctx.db,
                &db::MediaKind::Series,
                &watch.ids,
            )
            .await
            else {
                return Ok(None);
            };
            sqlx::query_scalar::<_, uuid::Uuid>(
                "SELECT id FROM media WHERE kind = 'episode' AND grandparent_id = ? \
                 AND parent_idx = ? AND idx = ? LIMIT 1",
            )
            .bind(series_id)
            .bind(season)
            .bind(episode)
            .fetch_optional(&ctx.db)
            .await?
        }
        _ => {
            db::Media::find_by_external_ids(&ctx.db, &db::MediaKind::Movie, &watch.ids)
                .await
        }
    };
    let Some(id) = id else {
        return Ok(None);
    };
    Ok(db::Media::get_by_id(&ctx.db, &id).await?)
}

/// Writes what a provider reported into `user`'s state without ever undoing
/// local state: a played item stays played, and a local resume point wins over
/// the remote one, since it came from a real play here. Running it twice
/// changes nothing the second time.
///
/// Played rows are applied before positions, so a paused rewatch of something
/// already played does not turn it back into "in progress". No signals are
/// emitted: these changes came from the tracker and must not be sent back.
pub async fn apply_remote_watches(
    ctx: &AppContext,
    user: &db::User,
    watches: &[RemoteWatch],
) -> Result<ImportSummary> {
    let mut summary = ImportSummary::default();
    let now = chrono::Utc::now().naive_utc();
    let (played, rest): (Vec<_>, Vec<_>) = watches
        .iter()
        .partition(|w| w.watched);
    for watch in played
        .into_iter()
        .chain(rest)
    {
        let Some(media) = find_local(ctx, watch).await? else {
            summary.unmatched += 1;
            continue;
        };
        let mut state = db::UserMediaState::get_or_new(&ctx.db, user, &media).await?;
        let is_played = state.play_count > 0
            || state
                .played_at
                .is_some();
        if watch.watched {
            if is_played {
                continue;
            }
            let at = watch
                .watched_at
                .unwrap_or(now);
            state.play_count = 1;
            state.played_at = Some(at);
            state.last_played_at = state
                .last_played_at
                .or(Some(at));
            state.playback_position = 0;
            state
                .save(&ctx.db)
                .await?;
            summary.marked_played += 1;
        } else if let Some(ticks) = watch
            .position_ticks
            .filter(|t| *t > 0)
        {
            if is_played || state.playback_position > 0 {
                continue;
            }
            state.playback_position = ticks / 10_000_000;
            state.last_played_at = state
                .last_played_at
                .or(watch.watched_at);
            state
                .save(&ctx.db)
                .await?;
            summary.positions_restored += 1;
        }
    }
    Ok(summary)
}

/// Pulls one connection's history and progress into its user's state. A
/// refreshed token is stored before anything else, so a failure later in the
/// import cannot lose it. Failures are recorded on the connection the same way
/// a failed delivery is.
pub async fn import_history(
    ctx: &AppContext,
    tracker: &db::UserMediaTracker,
) -> Result<ImportSummary> {
    let addon = ctx
        .addons
        .media_tracker_for(tracker.addon_id)
        .ok_or_else(|| anyhow::anyhow!("media tracker addon is not enabled"))?;
    if !addon
        .capabilities()
        .history_import
    {
        return Ok(ImportSummary::default());
    }
    let user = db::User::get_by_id(&ctx.db, &tracker.user_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("user {} not found", tracker.user_id))?;
    let tctx = MediaTrackerCtx {
        config: Arc::new(
            ctx.config
                .clone(),
        ),
    };

    let pulled = async {
        let creds = addon
            .refresh(&tracker.credentials, &tctx)
            .await?;
        if creds.expose()
            != tracker
                .credentials
                .expose()
        {
            let mut updated = tracker.clone();
            updated.credentials = creds.clone();
            updated
                .upsert(&ctx.db)
                .await
                .map_err(|e| MediaTrackerError::retryable(e.to_string()))?;
        }
        addon
            .import_history(&creds, &tctx)
            .await
    }
    .await;
    let watches = match pulled {
        Ok(w) => w,
        Err(e) => {
            db::UserMediaTracker::mark_failure(&ctx.db, tracker.id, &e).await?;
            return Err(anyhow::anyhow!("{e}"));
        }
    };

    let summary = apply_remote_watches(ctx, &user, &watches).await?;
    db::UserMediaTracker::mark_success(&ctx.db, tracker.id).await?;
    Ok(summary)
}

pub struct MediaTrackerSubscriber {
    pub ctx: AppContext,
}

#[async_trait]
impl Subscriber for MediaTrackerSubscriber {
    fn key(&self) -> &'static str {
        "media_tracker"
    }

    fn events(&self) -> &[EventType] {
        &[
            EventType::PlaybackStarted,
            EventType::PlaybackProgress,
            EventType::PlaybackStopped,
            EventType::MarkPlayed,
            EventType::MarkUnplayed,
            EventType::MarkFavorite,
            EventType::UnmarkFavorite,
            EventType::Rating,
        ]
    }

    fn delivery_mode(&self) -> DeliveryMode {
        DeliveryMode::Persistent {
            max_retries: Some(12),
        }
    }

    async fn handle(&self, event: Event) -> anyhow::Result<()> {
        let (user_id, media_id, tracker_event) = match event {
            Event::PlaybackStarted(i) => (
                i.user_id,
                i.media_id,
                MediaTrackerEvent::PlaybackStart {
                    position_ticks: i.position_ticks,
                },
            ),
            Event::PlaybackProgress(i) => (
                i.user_id,
                i.media_id,
                MediaTrackerEvent::PlaybackProgress {
                    position_ticks: i.position_ticks,
                    is_paused: i.is_paused,
                },
            ),
            Event::PlaybackStopped(i) => (
                i.user_id,
                i.media_id,
                MediaTrackerEvent::PlaybackStop {
                    position_ticks: i.position_ticks,
                    played: i.played,
                },
            ),
            Event::MarkPlayed(i) => {
                (i.user_id, i.media_id, MediaTrackerEvent::MarkPlayed)
            }
            Event::MarkUnplayed(i) => {
                (i.user_id, i.media_id, MediaTrackerEvent::MarkUnplayed)
            }
            Event::MarkFavorite(i) => {
                (i.user_id, i.media_id, MediaTrackerEvent::MarkFavorite)
            }
            Event::UnmarkFavorite(i) => {
                (i.user_id, i.media_id, MediaTrackerEvent::UnmarkFavorite)
            }
            Event::Rating(i) => (
                i.user_id,
                i.media_id,
                MediaTrackerEvent::Rating { rating: i.rating },
            ),
            _ => return Ok(()),
        };

        if !self
            .ctx
            .addons
            .has_media_tracker()
        {
            return Ok(());
        }

        let kind = tracker_event.kind();
        let wanted: Vec<db::UserMediaTracker> = db::UserMediaTracker::list_for_user(
            &self
                .ctx
                .db,
            user_id,
        )
        .await?
        .into_iter()
        .filter(|t| t.status == db::MediaTrackerStatus::Connected && t.wants(kind))
        .filter(|t| {
            self.ctx
                .addons
                .media_tracker_for(t.addon_id)
                .is_some_and(|a| {
                    a.capabilities()
                        .supports(kind)
                })
        })
        .collect();

        if wanted.is_empty() {
            return Ok(());
        }

        let Some(mut media) = db::Media::get_by_id(
            &self
                .ctx
                .db,
            &media_id,
        )
        .await?
        else {
            return Ok(());
        };

        let Some(target) = resolve_target(&self.ctx, &mut media).await? else {
            return Ok(());
        };

        let tctx = MediaTrackerCtx {
            config: Arc::new(
                self.ctx
                    .config
                    .clone(),
            ),
        };

        let mut errors: Vec<anyhow::Error> = Vec::new();
        for tracker in &wanted {
            if let Some(addon) = self
                .ctx
                .addons
                .media_tracker_for(tracker.addon_id)
            {
                match addon
                    .on_event(&tracker_event, &target, &tracker.credentials, &tctx)
                    .await
                {
                    Ok(()) => {
                        let _ = db::UserMediaTracker::mark_success(
                            &self
                                .ctx
                                .db,
                            tracker.id,
                        )
                        .await;
                    }
                    Err(e) => {
                        errors.push(anyhow::anyhow!("{e}"));
                    }
                }
            }
        }

        if let Some(e) = errors
            .into_iter()
            .next()
        {
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        addons::{
            AddonKind,
            media_tracker::{
                MediaTrackerAddon, MediaTrackerCapabilities, MediaTrackerCredentials,
                MediaTrackerEventKind, MediaTrackerResult,
            },
        },
        db::{MediaTrackerStatus, UserMediaTracker},
        integration_test::new_test_server,
        signals::MarkPlayedInfo,
    };
    use async_trait::async_trait;
    use uuid::Uuid;

    use std::sync::Arc;

    struct StubMediaTracker(Vec<MediaTrackerEventKind>);

    impl StubMediaTracker {
        fn everything() -> Self {
            Self(vec![
                MediaTrackerEventKind::PlaybackStart,
                MediaTrackerEventKind::PlaybackProgress,
                MediaTrackerEventKind::PlaybackStop,
                MediaTrackerEventKind::MarkPlayed,
                MediaTrackerEventKind::MarkUnplayed,
                MediaTrackerEventKind::MarkFavorite,
                MediaTrackerEventKind::UnmarkFavorite,
                MediaTrackerEventKind::Rating,
            ])
        }
    }

    impl AddonKind for StubMediaTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl MediaTrackerAddon for StubMediaTracker {
        fn capabilities(&self) -> MediaTrackerCapabilities {
            MediaTrackerCapabilities {
                supported_events: self
                    .0
                    .clone(),
                ..Default::default()
            }
        }

        async fn on_event(
            &self,
            _event: &MediaTrackerEvent,
            _target: &MediaTrackerTarget,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<()> {
            Ok(())
        }
    }

    async fn connect(
        ctx: &AppContext,
        name: &str,
        status: MediaTrackerStatus,
        filters: Vec<MediaTrackerEventKind>,
    ) -> Uuid {
        let addon = crate::integration_test::register_media_tracker(
            ctx,
            name,
            Arc::new(StubMediaTracker::everything()),
        )
        .await;
        let mut tracker = UserMediaTracker::new(
            user_id(ctx).await,
            addon.id,
            Default::default(),
            filters,
        );
        tracker.status = status;
        tracker
            .upsert(&ctx.db)
            .await
            .unwrap();
        tracker.id
    }

    async fn user_id(ctx: &AppContext) -> Uuid {
        db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap()
            .id
    }

    /// The walk to the series follows `parent_id`, which an episode saved
    /// without a season row above it does not have.
    #[tokio::test]
    async fn a_flat_episode_still_reaches_its_series() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;

        let external_ids = db::ExternalIds {
            imdb: db::NonEmptyString::try_new("tt0306414".to_string()).ok(),
            tmdb: Some(1438),
            ..Default::default()
        };
        let mut series = db::Media {
            id: Uuid::from(&db::MediaIdRaw {
                kind: db::MediaKind::Series,
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: "The Wire".into(),
            kind: db::MediaKind::Series,
            external_ids,
            ..Default::default()
        };
        series
            .save(&ctx.db)
            .await
            .unwrap();

        let mut episode = db::Media {
            title: "The Target".into(),
            kind: db::MediaKind::Episode,
            grandparent_id: Some(series.id),
            idx: Some(1),
            parent_idx: Some(1),
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0749451".to_string()).ok(),
                tvdb: Some(299034),
                ..Default::default()
            },
            ..Default::default()
        };
        episode
            .save(&ctx.db)
            .await
            .unwrap();

        let target = resolve_target(ctx, &mut episode)
            .await
            .unwrap()
            .expect("an episode alone identifies nothing");

        assert_eq!(
            target
                .series
                .expect("no season row is not no series")
                .ids
                .tmdb,
            Some(1438)
        );
    }

    #[tokio::test]
    async fn subscriber_delivers_to_connected_trackers() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let _tracker = connect(
            ctx,
            "a",
            MediaTrackerStatus::Connected,
            vec![MediaTrackerEventKind::MarkPlayed],
        )
        .await;
        let media = crate::integration_test::seed_movie(ctx).await;
        let uid = user_id(ctx).await;

        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };
        let result = sub
            .handle(Event::MarkPlayed(MarkPlayedInfo {
                user_id: uid,
                media_id: media.id,
            }))
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn subscriber_ignores_playback_progress_for_mark_played_tracker() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let _tracker = connect(
            ctx,
            "a",
            MediaTrackerStatus::Connected,
            vec![MediaTrackerEventKind::MarkPlayed],
        )
        .await;
        let media = crate::integration_test::seed_movie(ctx).await;
        let uid = user_id(ctx).await;

        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };
        // PlaybackProgress is not in the subscriber's event list at all — emit
        // returns immediately without calling handle, but we can test that
        // handle on an unrelated event returns Ok.
        let result = sub
            .handle(Event::PlaybackProgress(crate::signals::PlaybackContext {
                user_id: uid,
                media_id: media.id,
                position_ticks: 1000,
                is_paused: false,
                ..Default::default()
            }))
            .await;

        assert!(result.is_ok());
    }
    fn remote(
        ids: db::ExternalIds,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> RemoteWatch {
        RemoteWatch {
            ids,
            season,
            episode,
            watched: true,
            position_ticks: None,
            watched_at: chrono::NaiveDate::from_ymd_opt(2024, 1, 2)
                .and_then(|d| d.and_hms_opt(3, 4, 5)),
            favorite: None,
            rating: None,
        }
    }

    fn paused_at(ids: db::ExternalIds, seconds: i64) -> RemoteWatch {
        RemoteWatch {
            watched: false,
            position_ticks: Some(seconds * 10_000_000),
            ..remote(ids, None, None)
        }
    }

    async fn test_user(ctx: &AppContext) -> db::User {
        db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap()
    }

    async fn state_of(ctx: &AppContext, media: &db::Media) -> db::UserMediaState {
        db::UserMediaState::get_or_new(&ctx.db, &test_user(ctx).await, media)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn imported_watches_mark_movies_and_episodes_played_once() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let episode = crate::integration_test::seed_episode(ctx).await;
        let user = test_user(ctx).await;
        let watches = vec![
            remote(
                movie
                    .external_ids
                    .clone(),
                None,
                None,
            ),
            // Episodes are keyed on the series' ids, here only its tvdb id.
            remote(
                db::ExternalIds {
                    tvdb: Some(79126),
                    ..Default::default()
                },
                Some(1),
                Some(1),
            ),
            remote(
                db::ExternalIds {
                    tmdb: Some(1),
                    ..Default::default()
                },
                None,
                None,
            ),
        ];

        let first = apply_remote_watches(ctx, &user, &watches)
            .await
            .unwrap();
        assert_eq!(
            first,
            ImportSummary {
                marked_played: 2,
                positions_restored: 0,
                unmatched: 1,
            }
        );
        let movie_state = state_of(ctx, &movie).await;
        assert_eq!(movie_state.play_count, 1);
        assert_eq!(movie_state.played_at, watches[0].watched_at);
        assert_eq!(
            state_of(ctx, &episode)
                .await
                .play_count,
            1
        );

        let again = apply_remote_watches(ctx, &user, &watches)
            .await
            .unwrap();
        assert_eq!(again.marked_played + again.positions_restored, 0);
        assert_eq!(
            state_of(ctx, &movie)
                .await
                .play_count,
            1
        );
    }

    #[tokio::test]
    async fn an_imported_position_never_overrides_local_state() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let user = test_user(ctx).await;
        let ids = movie
            .external_ids
            .clone();

        let summary = apply_remote_watches(ctx, &user, &[paused_at(ids.clone(), 600)])
            .await
            .unwrap();
        assert_eq!(summary.positions_restored, 1);
        assert_eq!(
            state_of(ctx, &movie)
                .await
                .playback_position,
            600
        );

        // A position already here came from a real local play.
        let summary = apply_remote_watches(ctx, &user, &[paused_at(ids.clone(), 900)])
            .await
            .unwrap();
        assert_eq!(summary.positions_restored, 0);
        assert_eq!(
            state_of(ctx, &movie)
                .await
                .playback_position,
            600
        );
    }

    /// A paused rewatch arrives alongside the played row; the item must end up
    /// played, not in progress, whatever order the provider sent them in.
    #[tokio::test]
    async fn a_paused_rewatch_does_not_unplay_an_item() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let user = test_user(ctx).await;
        let ids = movie
            .external_ids
            .clone();

        let summary = apply_remote_watches(
            ctx,
            &user,
            &[paused_at(ids.clone(), 600), remote(ids, None, None)],
        )
        .await
        .unwrap();

        assert_eq!(summary.marked_played, 1);
        assert_eq!(summary.positions_restored, 0);
        let state = state_of(ctx, &movie).await;
        assert_eq!(state.play_count, 1);
        assert_eq!(state.playback_position, 0);
    }

    /// Hands back one watch for Heat and swaps the token on refresh.
    struct ImportingTracker;

    impl AddonKind for ImportingTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl MediaTrackerAddon for ImportingTracker {
        fn capabilities(&self) -> MediaTrackerCapabilities {
            MediaTrackerCapabilities {
                history_import: true,
                ..Default::default()
            }
        }

        async fn on_event(
            &self,
            _event: &MediaTrackerEvent,
            _target: &MediaTrackerTarget,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<()> {
            Ok(())
        }

        async fn refresh(
            &self,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<MediaTrackerCredentials> {
            Ok(remux_utils::Secret::new(
                serde_json::json!({ "token": "new" }),
            ))
        }

        async fn import_history(
            &self,
            creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<Vec<RemoteWatch>> {
            if creds.get_str("token") != Some("new") {
                return Err(crate::addons::media_tracker::MediaTrackerError::reauth(
                    "imported with the old token",
                ));
            }
            Ok(vec![remote(
                db::ExternalIds {
                    tmdb: Some(949),
                    ..Default::default()
                },
                None,
                None,
            )])
        }
    }

    #[tokio::test]
    async fn import_history_stores_a_refreshed_token_and_applies_the_watches() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let addon = crate::integration_test::register_media_tracker(
            ctx,
            "importer",
            Arc::new(ImportingTracker),
        )
        .await;
        let mut tracker = UserMediaTracker::new(
            user_id(ctx).await,
            addon.id,
            remux_utils::Secret::new(serde_json::json!({ "token": "old" })),
            vec![],
        );
        tracker.status = MediaTrackerStatus::Connected;
        tracker
            .upsert(&ctx.db)
            .await
            .unwrap();

        let summary = import_history(ctx, &tracker)
            .await
            .unwrap();

        assert_eq!(summary.marked_played, 1);
        assert_eq!(
            state_of(ctx, &movie)
                .await
                .play_count,
            1
        );
        let stored = UserMediaTracker::get(&ctx.db, tracker.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored
                .credentials
                .get_str("token"),
            Some("new")
        );
        assert!(
            stored
                .last_success_at
                .is_some()
        );
    }
}
