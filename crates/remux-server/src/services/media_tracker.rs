//! Describing the item a delivery names, the subscriber that scrobbles it, and
//! importing a provider's history into a user's state.

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use anyhow::{Error, Result};
use async_trait::async_trait;
use chrono::Datelike;
use tracing::warn;

use crate::{
    AppContext,
    addons::media_tracker::{
        MediaTrackerAddon, MediaTrackerCredentials, MediaTrackerCtx, MediaTrackerError,
        MediaTrackerEvent, MediaTrackerTarget, RemoteWatch,
    },
    db,
    signals::{Event, EventType, Subscriber, backoff_seconds},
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
        runtime_secs: media.runtime,
    }
}

/// The series an episode hangs off. The ancestor walk follows `parent_id`, so
/// an episode saved without a season row above it falls back to the
/// `grandparent_id` its row names, which `Media::validate` requires of it.
pub(crate) async fn series_of(
    ctx: &AppContext,
    media: &db::Media,
) -> Result<Option<db::Media>> {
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
    /// Played locally because an earlier import found them watched on the
    /// tracker, and un-played now that it no longer has them. Only with
    /// `mirror_unwatched` on.
    pub marked_unplayed: usize,
    /// No local item carries the ids the provider sent.
    pub unmatched: usize,
    /// The provider reported no activity since the last import, so its
    /// history was not read.
    pub unchanged: bool,
}

/// Even with no remote activity, history is read in full at least this often,
/// so an item added to the library after it was watched elsewhere is still
/// marked played.
const FULL_IMPORT_EVERY_HOURS: i64 = 24;

/// The local item each provider row names, in order: a movie by its ids, or an
/// episode by its series' ids plus season and episode numbers. Providers send
/// one row per episode, so shows, movies and episodes are each resolved in a
/// few queries for the whole list rather than one per row.
async fn find_local_ids(
    ctx: &AppContext,
    watches: &[&RemoteWatch],
) -> Result<Vec<Option<uuid::Uuid>>> {
    let numbers = |w: &RemoteWatch| {
        w.season
            .zip(w.episode)
    };
    let (episodes, movies): (Vec<_>, Vec<_>) = watches
        .iter()
        .partition(|w| numbers(w).is_some());
    let ids_of = |rows: &[&&RemoteWatch]| -> Vec<db::ExternalIds> {
        rows.iter()
            .map(|w| {
                w.ids
                    .clone()
            })
            .collect()
    };
    let mut movie_ids = db::Media::find_many_by_external_ids(
        &ctx.db,
        &db::MediaKind::Movie,
        &ids_of(&movies),
    )
    .await?
    .into_iter();
    let series_ids = db::Media::find_many_by_external_ids(
        &ctx.db,
        &db::MediaKind::Series,
        &ids_of(&episodes),
    )
    .await?;
    let mut matched: Vec<uuid::Uuid> = series_ids
        .iter()
        .flatten()
        .copied()
        .collect();
    matched.sort_unstable();
    matched.dedup();
    let by_number = db::Media::episode_ids_by_number(&ctx.db, &matched).await?;
    let mut series_ids = series_ids.into_iter();

    Ok(watches
        .iter()
        .map(|w| match numbers(w) {
            Some((season, episode)) => series_ids
                .next()
                .flatten()
                .and_then(|series| {
                    by_number
                        .get(&(series, season, episode))
                        .copied()
                }),
            None => movie_ids
                .next()
                .flatten(),
        })
        .collect())
}

/// Writes what a provider reported into `user`'s state without ever undoing
/// local state: a played item stays played, and a local resume point wins over
/// the remote one, since it came from a real play here. Running it twice
/// changes nothing the second time.
///
/// Played rows go through [`db::Media::mark_played_at`], so a finished season
/// or series ends up played exactly as if it had been marked here. They are
/// applied before positions, so a paused rewatch of something already played
/// does not turn it back into "in progress". No signals are emitted: these
/// changes came from the tracker and must not be sent back.
pub async fn apply_remote_watches(
    ctx: &AppContext,
    user: &db::User,
    watches: &[RemoteWatch],
) -> Result<ImportSummary> {
    Ok(apply_watches(ctx, user, watches)
        .await?
        .0)
}

/// What one import found watched on the tracker: each item as the tracker
/// names it, with the local item it matched this time if any, and which
/// kinds the tracker reported at all, matched or not.
#[derive(Debug, Default)]
struct WatchedOnTracker {
    items: Vec<(db::TrackedItem, Option<uuid::Uuid>)>,
    any_movie: bool,
    any_episode: bool,
}

/// `watch` as the tracker names it: by its own id when it sends one, else by
/// the first of imdb, tmdb and tvdb; an episode adds season and episode.
/// `None` when it carries no id at all, so could never match anything.
fn tracked_item(watch: &RemoteWatch) -> Option<db::TrackedItem> {
    let ids = &watch.ids;
    let id = match (&watch.provider_id, &ids.imdb, ids.tmdb, ids.tvdb) {
        (Some(p), ..) => format!("id:{p}"),
        (None, Some(imdb), ..) => format!("imdb:{imdb}"),
        (None, None, Some(tmdb), _) => format!("tmdb:{tmdb}"),
        (None, None, None, Some(tvdb)) => format!("tvdb:{tvdb}"),
        (None, None, None, None) => return None,
    };
    let numbers = watch
        .season
        .zip(watch.episode);
    Some(db::TrackedItem {
        item: match numbers {
            Some((season, episode)) => format!("{id}/{season}/{episode}"),
            None => id,
        },
        imdb: ids
            .imdb
            .as_ref()
            .map(|s| s.to_string()),
        tmdb: ids.tmdb,
        tvdb: ids.tvdb,
        season: numbers.map(|(s, _)| s),
        episode: numbers.map(|(_, e)| e),
    })
}

/// Whether a play here has any date recorded.
fn has_play_date(state: &db::UserMediaState) -> bool {
    state
        .played_at
        .is_some()
        || state
            .last_played_at
            .is_some()
}

/// [`apply_remote_watches`], also returning what was found watched, so
/// mirroring un-watched items needs no lookups of its own.
async fn apply_watches(
    ctx: &AppContext,
    user: &db::User,
    watches: &[RemoteWatch],
) -> Result<(ImportSummary, WatchedOnTracker)> {
    let mut summary = ImportSummary::default();
    let mut found = WatchedOnTracker::default();
    let now = chrono::Utc::now().naive_utc();
    let release_threshold = db::Settings::get_config_or_default(&ctx.db)
        .await
        .release_date_threshold();
    let (played, rest): (Vec<_>, Vec<_>) = watches
        .iter()
        .partition(|w| w.watched);
    let watches: Vec<&RemoteWatch> = played
        .into_iter()
        .chain(rest)
        .collect();
    let ids = find_local_ids(ctx, &watches).await?;

    // A re-run mostly finds everything already done: decide that from the
    // states alone, and load an item only when it may need a write.
    let mut wanted: Vec<uuid::Uuid> = ids
        .iter()
        .flatten()
        .copied()
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    let known =
        db::UserMediaState::get_many_by_media_ids(&ctx.db, user.id, &wanted).await?;

    for (watch, id) in watches
        .into_iter()
        .zip(ids)
    {
        let is_episode = watch
            .episode
            .is_some();
        if watch.watched {
            found.any_episode |= is_episode;
            found.any_movie |= !is_episode;
            if let Some(item) = tracked_item(watch) {
                found
                    .items
                    .push((item, id));
            }
        }
        let Some(id) = id else {
            summary.unmatched += 1;
            continue;
        };
        let restores = !watch.watched
            && watch
                .position_ticks
                .is_some_and(|t| t > 0);
        if !watch.watched && !restores {
            continue;
        }
        // Only ever a reason to skip: a row read before this run's writes can
        // be stale, so anything else is decided on the loaded state below.
        if let Some(state) = known.get(&id) {
            let is_played = state.play_count > 0
                || state
                    .played_at
                    .is_some();
            let fills_date = watch.watched
                && watch
                    .watched_at
                    .is_some()
                && !has_play_date(state);
            if (is_played && !fills_date) || (restores && state.playback_position > 0) {
                continue;
            }
        }
        let Some(media) = db::Media::get_by_id(&ctx.db, &id).await? else {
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
                // Played here with no date at all: take the tracker's, so
                // date-based rules see the play. A date already here wins,
                // and the play count is left alone.
                if let Some(at) = watch
                    .watched_at
                    .filter(|_| !has_play_date(&state))
                {
                    state.played_at = Some(at);
                    state.last_played_at = Some(at);
                    state
                        .save(&ctx.db)
                        .await?;
                }
                continue;
            }
            let at = watch
                .watched_at
                .unwrap_or(now);
            let mut state = media
                .mark_played_at(&ctx.db, user, true, release_threshold, at)
                .await?;
            if state
                .last_played_at
                .is_none()
            {
                state.last_played_at = Some(at);
                state
                    .save(&ctx.db)
                    .await?;
            }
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
    Ok((summary, found))
}

/// Un-plays what the previous import found watched on the tracker and this
/// one did not, then records this import's list for the next. Both lists
/// name items the way the tracker does, so only an item gone from the
/// tracker counts as un-watched, and only that one is then matched to a
/// local item: one still there that fails to match the library this time is
/// left alone. Only items on the previous list are candidates, so a play
/// that never came from the tracker (made here with pushing off, say) is
/// never undone. An item played here since the previous import is left
/// alone too: local activity wins.
///
/// A kind the tracker reported none of this time, while the previous import
/// had some, is left alone rather than read as "everything was un-watched":
/// that is far more likely a provider answering in a shape it was not asked
/// for than a user clearing their whole history.
async fn mirror_unwatched(
    ctx: &AppContext,
    user: &db::User,
    tracker: &db::UserMediaTracker,
    found: &WatchedOnTracker,
) -> Result<usize> {
    let before = db::UserMediaTracker::imported_items(&ctx.db, tracker.id).await?;
    let still: std::collections::HashSet<&str> = found
        .items
        .iter()
        .map(|(item, _)| {
            item.item
                .as_str()
        })
        .collect();
    let reported = |is_episode: bool| {
        if is_episode {
            found.any_episode
        } else {
            found.any_movie
        }
    };
    let mut gone = Vec::new();
    let mut held_back = 0usize;
    for item in &before {
        if still.contains(
            item.item
                .as_str(),
        ) {
            continue;
        }
        if reported(item.is_episode()) {
            gone.push(RemoteWatch {
                ids: db::ExternalIds {
                    imdb: item
                        .imdb
                        .clone()
                        .and_then(|s| db::NonEmptyString::try_new(s).ok()),
                    tmdb: item.tmdb,
                    tvdb: item.tvdb,
                    ..Default::default()
                },
                provider_id: None,
                season: item.season,
                episode: item.episode,
                watched: true,
                position_ticks: None,
                watched_at: None,
                favorite: None,
                rating: None,
            });
        } else {
            held_back += 1;
        }
    }
    if held_back > 0 {
        warn!(
            tracker = %tracker.id,
            held_back,
            "tracker reported nothing watched of a kind it had before, not un-playing those"
        );
    }

    let mut unplayed = 0;
    if !gone.is_empty() {
        // A local item that something still on the tracker matched stays,
        // even if another entry for it is gone.
        let kept: std::collections::HashSet<uuid::Uuid> = found
            .items
            .iter()
            .filter_map(|(_, id)| *id)
            .collect();
        let gone: Vec<&RemoteWatch> = gone
            .iter()
            .collect();
        let mut ids: Vec<uuid::Uuid> = find_local_ids(ctx, &gone)
            .await?
            .into_iter()
            .flatten()
            .filter(|id| !kept.contains(id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let states =
            db::UserMediaState::get_many_by_media_ids(&ctx.db, user.id, &ids).await?;
        for id in ids {
            let Some(state) = states.get(&id) else {
                continue;
            };
            let played = state.play_count > 0
                || state
                    .played_at
                    .is_some();
            let touched_since = tracker
                .imported_at
                .is_none_or(|at| {
                    state
                        .played_at
                        .max(state.last_played_at)
                        .is_some_and(|t| t > at)
                });
            if !played || touched_since {
                continue;
            }
            let Some(media) = db::Media::get_by_id(&ctx.db, &id).await? else {
                continue;
            };
            media
                .mark_unplayed(&ctx.db, user, true)
                .await?;
            unplayed += 1;
        }
    }

    // Recorded for next time: what matched a local item now, plus what was
    // recorded before and is still there, matched or not. A held-back kind
    // keeps its old entries, so it is judged again next time.
    let known: std::collections::HashSet<&str> = before
        .iter()
        .map(|item| {
            item.item
                .as_str()
        })
        .collect();
    let mut keep: Vec<db::TrackedItem> = found
        .items
        .iter()
        .filter(|(item, id)| {
            id.is_some()
                || known.contains(
                    item.item
                        .as_str(),
                )
        })
        .map(|(item, _)| item.clone())
        .collect();
    keep.extend(
        before
            .iter()
            .filter(|item| !reported(item.is_episode()))
            .cloned(),
    );
    db::UserMediaTracker::set_imported_items(&ctx.db, tracker.id, &keep).await?;
    Ok(unplayed)
}

/// One lock per connection, so only one refresh of its token runs at a time.
static REFRESH_LOCKS: OnceLock<
    std::sync::Mutex<HashMap<uuid::Uuid, Arc<tokio::sync::Mutex<()>>>>,
> = OnceLock::new();

fn refresh_lock(tracker_id: uuid::Uuid) -> Arc<tokio::sync::Mutex<()>> {
    REFRESH_LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(tracker_id)
        .or_default()
        .clone()
}

/// The connection's current credentials, refreshed first when the provider
/// says they need it, and `None` when the connection is gone.
///
/// Providers that rotate refresh tokens refuse a second refresh with the old
/// one, so two callers holding the same stale snapshot (a scheduled import
/// next to the one started at sign-in) must not both refresh. Refreshes run
/// one at a time per connection, and each re-reads the row first, so the
/// second caller sees the pair the first stored. A new pair is stored by
/// row id, never re-inserting a connection the user removed meanwhile.
pub async fn fresh_credentials(
    ctx: &AppContext,
    addon: &dyn MediaTrackerAddon,
    tracker_id: uuid::Uuid,
    tctx: &MediaTrackerCtx,
) -> std::result::Result<Option<MediaTrackerCredentials>, MediaTrackerError> {
    let lock = refresh_lock(tracker_id);
    let _guard = lock
        .lock()
        .await;
    let Some(current) = db::UserMediaTracker::get(&ctx.db, tracker_id)
        .await
        .map_err(|e| MediaTrackerError::retryable(e.to_string()))?
    else {
        return Ok(None);
    };
    let creds = addon
        .refresh(&current.credentials, tctx)
        .await?;
    if creds.expose()
        != current
            .credentials
            .expose()
    {
        db::UserMediaTracker::set_credentials(&ctx.db, tracker_id, &creds)
            .await
            .map_err(|e| MediaTrackerError::retryable(e.to_string()))?;
    }
    Ok(Some(creds))
}

/// Pulls one connection's history and progress into its user's state. A
/// refreshed token is stored before anything else, so a failure later in the
/// import cannot lose it. Failures are recorded on the connection the same way
/// a failed delivery is. A connection removed before the import starts is
/// left alone.
///
/// When the provider has an activity marker and it still matches the one
/// stored by the last full import, that one call is all a quiet user costs.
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

    let started = chrono::Utc::now().naive_utc();
    let recent = tracker
        .imported_at
        .is_some_and(|at| {
            started - at < chrono::Duration::hours(FULL_IMPORT_EVERY_HOURS)
        });
    let pulled = async {
        let Some(creds) =
            fresh_credentials(ctx, addon.as_ref(), tracker.id, &tctx).await?
        else {
            return Ok(None);
        };
        // Read before the history, so activity landing in between is seen as
        // a change next time rather than lost. The check can only skip work:
        // if it fails, read the history in full.
        let marker = match addon
            .activity_marker(&creds, &tctx)
            .await
        {
            Ok(marker) => marker,
            Err(e) => {
                warn!(tracker = %tracker.id, error = %e, "tracker activity check failed, importing in full");
                None
            }
        };
        if recent && marker.is_some() && marker == tracker.activity_marker {
            return Ok(Some((marker, None)));
        }
        addon
            .import_history(&creds, &tctx)
            .await
            .map(|w| Some((marker, Some(w))))
    }
    .await;
    let (marker, history) = match pulled {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(ImportSummary::default()),
        Err(e) => {
            db::UserMediaTracker::mark_failure(&ctx.db, tracker.id, &e).await?;
            return Err(anyhow::anyhow!("{e}"));
        }
    };
    let Some(history) = history else {
        db::UserMediaTracker::mark_success(&ctx.db, tracker.id).await?;
        return Ok(ImportSummary {
            unchanged: true,
            ..Default::default()
        });
    };

    let (mut summary, found) = apply_watches(ctx, &user, &history.watches).await?;
    if tracker.mirror_unwatched {
        if history.complete {
            summary.marked_unplayed =
                mirror_unwatched(ctx, &user, tracker, &found).await?;
        } else {
            // Whatever is past the cut is missing from it, not un-watched.
            // The recorded list stays as it was, for the next full read.
            warn!(
                tracker = %tracker.id,
                "tracker history was only partly read, not un-playing anything"
            );
        }
    }
    db::UserMediaTracker::set_imported(&ctx.db, tracker.id, marker.as_deref(), started)
        .await?;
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

    /// The retry unit is the connection, not the event, so the bus delivers
    /// once and the retries happen here.
    async fn handle(&self, event: Event) -> anyhow::Result<()> {
        if let Event::PlaybackStarted(i) = &event {
            note_start(i.user_id, i.media_id, i.position_ticks);
        }
        let Some((user_id, media_id, tracker_event)) = tracker_event(event) else {
            return Ok(());
        };
        self.hold(user_id, media_id, &tracker_event)
            .await?;

        // A connection that took the event is never sent it again: only the
        // ones that failed with a retryable error are tried on the next round.
        let mut pending: Option<Vec<uuid::Uuid>> = None;
        let mut attempt = 0u32;
        loop {
            match self
                .deliver(user_id, media_id, &tracker_event, pending.as_deref())
                .await
            {
                Ok(failed) if failed.is_empty() => return Ok(()),
                Ok(failed) => pending = Some(failed),
                Err(e) => warn!(user = %user_id, error = %e, "tracker delivery failed"),
            }
            attempt += 1;
            if attempt >= MAX_DELIVERY_ATTEMPTS {
                warn!(user = %user_id, attempt, "tracker delivery exhausted retries");
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(backoff_seconds(
                attempt,
            )))
            .await;
        }
    }
}

const MAX_DELIVERY_ATTEMPTS: u32 = 12;

/// Who and what a bus event is about, as a tracker sees it.
fn tracker_event(event: Event) -> Option<(uuid::Uuid, uuid::Uuid, MediaTrackerEvent)> {
    Some(match event {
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
        Event::MarkPlayed(i) => (i.user_id, i.media_id, MediaTrackerEvent::MarkPlayed),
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
        _ => return None,
    })
}

/// Whether a connection with a deferred push keeps this event off the wire: a
/// scrobble says nothing once the item is no longer playing, and a finished
/// watch is held and sent later, if still needed, by `send_deferred`.
fn holds(tracker: &db::UserMediaTracker, event: &MediaTrackerEvent) -> bool {
    tracker.defer_minutes > 0
        && matches!(
            event,
            MediaTrackerEvent::PlaybackStart { .. }
                | MediaTrackerEvent::PlaybackProgress { .. }
                | MediaTrackerEvent::PlaybackStop { .. }
                | MediaTrackerEvent::MarkPlayed
        )
}

/// Woken when a watch is held, so the worker's wait ends at the earliest due
/// time and not at the one it first slept for.
static HELD: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Where and when each item's playback started, by user, so a stop can be told
/// from an app syncing a watch it made offline. Kept in memory: after a restart
/// a stop has no start and counts as a watch.
static STARTS: OnceLock<
    std::sync::Mutex<HashMap<(uuid::Uuid, uuid::Uuid), (std::time::Instant, i64)>>,
> = OnceLock::new();

/// Items whose finish was just taken for a sync, so the mark that follows it is
/// not read as a watch.
static SYNCS: OnceLock<
    std::sync::Mutex<HashMap<(uuid::Uuid, uuid::Uuid), std::time::Instant>>,
> = OnceLock::new();

/// How long after a sync a mark is still part of it.
const SYNC_MARK_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

fn note_start(user_id: uuid::Uuid, media_id: uuid::Uuid, position_ticks: i64) {
    let mut starts = STARTS
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    // A playback that never reports its stop is dropped after a day.
    starts.retain(|_, (at, _)| at.elapsed() < std::time::Duration::from_secs(86_400));
    starts.insert(
        (user_id, media_id),
        (std::time::Instant::now(), position_ticks),
    );
}

/// Whether the playback that ends here moved through the item much faster than
/// real time. Takes the start of the session, so it is asked once per stop.
fn is_sync(user_id: uuid::Uuid, media_id: uuid::Uuid, stop_ticks: i64) -> bool {
    let started = STARTS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .remove(&(user_id, media_id));
    let Some((at, start_ticks)) = started else {
        return false;
    };
    let elapsed_ticks = at
        .elapsed()
        .as_nanos() as i64
        / 100;
    let sync = elapsed_ticks.saturating_mul(2) < stop_ticks - start_ticks;
    if sync {
        SYNCS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert((user_id, media_id), std::time::Instant::now());
    }
    sync
}

fn recently_synced(user_id: uuid::Uuid, media_id: uuid::Uuid) -> bool {
    SYNCS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(&(user_id, media_id))
        .is_some_and(|at| at.elapsed() < SYNC_MARK_WINDOW)
}

/// How far back from the stop a play by another app can have begun: the
/// runtime, plus half an hour for pauses.
fn report_window(target: &MediaTrackerTarget) -> chrono::Duration {
    chrono::Duration::seconds(
        target
            .runtime_secs
            .unwrap_or(2 * 3600),
    ) + chrono::Duration::minutes(30)
}

impl MediaTrackerSubscriber {
    /// Holds a finished watch for each connection that defers its pushes, and
    /// drops what is held for an item that is un-marked.
    async fn hold(
        &self,
        user_id: uuid::Uuid,
        media_id: uuid::Uuid,
        event: &MediaTrackerEvent,
    ) -> Result<()> {
        if matches!(event, MediaTrackerEvent::MarkUnplayed) {
            return db::DeferredWatch::cancel_for_user(
                &self
                    .ctx
                    .db,
                user_id,
                media_id,
            )
            .await;
        }
        let resume = match event {
            MediaTrackerEvent::MarkPlayed
            | MediaTrackerEvent::PlaybackStop { played: true, .. } => None,
            MediaTrackerEvent::PlaybackStop {
                position_ticks,
                played: false,
            } => Some(*position_ticks),
            _ => return Ok(()),
        };
        let synced = match event {
            MediaTrackerEvent::PlaybackStop {
                position_ticks,
                played: true,
            } => is_sync(user_id, media_id, *position_ticks),
            MediaTrackerEvent::MarkPlayed => recently_synced(user_id, media_id),
            _ => false,
        };
        let now = chrono::Utc::now().naive_utc();
        let mut held = false;
        for t in db::UserMediaTracker::list_for_user(
            &self
                .ctx
                .db,
            user_id,
        )
        .await?
        {
            let supported = self
                .ctx
                .addons
                .media_tracker_for(t.addon_id)
                .is_some_and(|a| {
                    a.capabilities()
                        .deferred_push
                });
            if synced && t.skip_syncs {
                continue;
            }
            if t.defer_minutes > 0 && supported && t.wants(event.kind()) {
                let due = now + chrono::Duration::minutes(t.defer_minutes);
                db::DeferredWatch::hold(
                    &self
                        .ctx
                        .db,
                    t.id,
                    media_id,
                    now,
                    due,
                    resume,
                )
                .await?;
                held = true;
            }
        }
        if held {
            HELD.notify_one();
        }
        Ok(())
    }

    /// Sends the event once to each connected tracker that wants it, or only
    /// to the connections in `only`, and returns the ones that failed with a
    /// retryable error. Rows are read again each round, so a retry uses the
    /// latest credentials and skips a connection removed in the meantime.
    async fn deliver(
        &self,
        user_id: uuid::Uuid,
        media_id: uuid::Uuid,
        tracker_event: &MediaTrackerEvent,
        only: Option<&[uuid::Uuid]>,
    ) -> Result<Vec<uuid::Uuid>> {
        if !self
            .ctx
            .addons
            .has_media_tracker()
        {
            return Ok(Vec::new());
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
        .filter(|t| only.is_none_or(|ids| ids.contains(&t.id)))
        .filter(|t| t.status == db::MediaTrackerStatus::Connected && t.wants(kind))
        .filter(|t| !holds(t, tracker_event))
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
            return Ok(Vec::new());
        }

        let Some(mut media) = db::Media::get_by_id(
            &self
                .ctx
                .db,
            &media_id,
        )
        .await?
        else {
            return Ok(Vec::new());
        };

        let Some(target) = resolve_target(&self.ctx, &mut media).await? else {
            return Ok(Vec::new());
        };

        let tctx = MediaTrackerCtx {
            config: Arc::new(
                self.ctx
                    .config
                    .clone(),
            ),
        };

        // A scrobble only means something while the item plays: one sent
        // minutes late would show it playing after it stopped. Only a
        // retryable failure of a lasting change is tried again, and a finished
        // stop is one: nothing else tells the tracker the item was watched.
        let playback = matches!(
            tracker_event,
            MediaTrackerEvent::PlaybackStart { .. }
                | MediaTrackerEvent::PlaybackProgress { .. }
                | MediaTrackerEvent::PlaybackStop { played: false, .. }
        );
        let mut failed = Vec::new();
        for tracker in &wanted {
            let Some(addon) = self
                .ctx
                .addons
                .media_tracker_for(tracker.addon_id)
            else {
                continue;
            };
            let delivered = async {
                let Some(creds) =
                    fresh_credentials(&self.ctx, addon.as_ref(), tracker.id, &tctx)
                        .await?
                else {
                    return Ok(());
                };
                addon
                    .on_event(tracker_event, &target, &creds, &tctx)
                    .await
            }
            .await;
            match delivered {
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
                    let _ = db::UserMediaTracker::mark_failure(
                        &self
                            .ctx
                            .db,
                        tracker.id,
                        &e,
                    )
                    .await;
                    warn!(user = %user_id, addon = %tracker.addon_id, error = %e, "tracker delivery failed");
                    if !playback && e.is_retryable() {
                        failed.push(tracker.id);
                    }
                }
            }
        }
        Ok(failed)
    }
}

/// Sends the watches whose hold has run out, then sleeps until the next one is
/// due or a new one is held. Held watches are in the database, so a restart
/// picks them up again; nothing runs while none are held.
pub fn spawn_deferred_worker(ctx: AppContext) {
    tokio::spawn(async move {
        loop {
            let wait = match db::DeferredWatch::next_due(&ctx.db).await {
                Ok(Some(due)) => {
                    let now = chrono::Utc::now().naive_utc();
                    if due <= now {
                        send_deferred(&ctx, now).await;
                        continue;
                    }
                    Some(
                        (due - now)
                            .to_std()
                            .unwrap_or_default(),
                    )
                }
                Ok(None) => None,
                Err(e) => {
                    warn!(error = %e, "could not read the held tracker watches");
                    Some(std::time::Duration::from_secs(60))
                }
            };
            match wait {
                Some(wait) => {
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = HELD.notified() => {}
                    }
                }
                None => {
                    HELD.notified()
                        .await
                }
            }
        }
    });
}

/// What became of one held watch.
enum Held {
    /// Sent, or not needed: done with it.
    Done,
    /// Failed in a way that may pass.
    Retry,
}

/// Sends each held watch that is due and has not been reported by another app.
pub async fn send_deferred(ctx: &AppContext, now: chrono::NaiveDateTime) {
    let due = match db::DeferredWatch::due(&ctx.db, now).await {
        Ok(due) => due,
        Err(e) => {
            warn!(error = %e, "could not read the held tracker watches");
            return;
        }
    };
    for held in due {
        let outcome = match send_one(ctx, &held).await {
            Ok(held) => held,
            Err(e) => {
                warn!(tracker = %held.tracker_id, error = %e, "held tracker watch failed");
                if e.is_retryable() {
                    Held::Retry
                } else {
                    Held::Done
                }
            }
        };
        let kept = match outcome {
            Held::Retry if (held.attempts as u32) < MAX_DELIVERY_ATTEMPTS => {
                let wait = backoff_seconds(held.attempts as u32 + 1);
                db::DeferredWatch::retry_at(
                    &ctx.db,
                    held.tracker_id,
                    held.media_id,
                    chrono::Utc::now().naive_utc()
                        + chrono::Duration::seconds(wait as i64),
                )
                .await
            }
            _ => {
                db::DeferredWatch::release(&ctx.db, held.tracker_id, held.media_id)
                    .await
            }
        };
        if let Err(e) = kept {
            warn!(error = %e, "could not update a held tracker watch");
        }
    }
}

async fn send_one(
    ctx: &AppContext,
    held: &db::DeferredWatch,
) -> std::result::Result<Held, MediaTrackerError> {
    let retry = |e: anyhow::Error| MediaTrackerError::retryable(e.to_string());
    let Some(tracker) = db::UserMediaTracker::get(&ctx.db, held.tracker_id)
        .await
        .map_err(retry)?
    else {
        return Ok(Held::Done);
    };
    let Some(addon) = ctx
        .addons
        .media_tracker_for(tracker.addon_id)
    else {
        return Ok(Held::Done);
    };
    if tracker.status != db::MediaTrackerStatus::Connected || tracker.defer_minutes == 0
    {
        return Ok(Held::Done);
    }
    let Some(mut media) = db::Media::get_by_id(&ctx.db, &held.media_id)
        .await
        .map_err(|e| MediaTrackerError::retryable(e.to_string()))?
    else {
        return Ok(Held::Done);
    };
    let Some(target) = resolve_target(ctx, &mut media)
        .await
        .map_err(retry)?
    else {
        return Ok(Held::Done);
    };
    let tctx = MediaTrackerCtx {
        config: Arc::new(
            ctx.config
                .clone(),
        ),
    };
    let Some(creds) = fresh_credentials(ctx, addon.as_ref(), tracker.id, &tctx).await?
    else {
        return Ok(Held::Done);
    };
    let at = held
        .happened_at
        .and_utc();
    let since = at - report_window(&target);
    let result = async {
        if let Some(position_ticks) = held.position_ticks {
            if addon
                .already_paused(&target, since, &creds, &tctx)
                .await?
            {
                return Ok(());
            }
            let stop = MediaTrackerEvent::PlaybackStop {
                position_ticks,
                played: false,
            };
            return addon
                .on_event(&stop, &target, &creds, &tctx)
                .await;
        }
        if addon
            .already_reported(&target, since, &creds, &tctx)
            .await?
        {
            return Ok(());
        }
        addon
            .push_watch(&target, at, &creds, &tctx)
            .await
    }
    .await;
    match &result {
        Ok(()) => {
            let _ = db::UserMediaTracker::mark_success(&ctx.db, tracker.id).await;
        }
        Err(e) => {
            let _ = db::UserMediaTracker::mark_failure(&ctx.db, tracker.id, e).await;
        }
    }
    result.map(|()| Held::Done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        addons::{
            AddonKind,
            media_tracker::{
                MediaTrackerAddon, MediaTrackerCapabilities, MediaTrackerCredentials,
                MediaTrackerEventKind, MediaTrackerResult, RemoteHistory,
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
    /// Counts the events it is sent, failing each with a retryable error
    /// when `down`.
    struct FlakyTracker {
        down: bool,
        sent: std::sync::atomic::AtomicUsize,
    }

    impl AddonKind for FlakyTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl MediaTrackerAddon for FlakyTracker {
        fn capabilities(&self) -> MediaTrackerCapabilities {
            MediaTrackerCapabilities {
                supported_events: vec![MediaTrackerEventKind::MarkPlayed],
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
            self.sent
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.down {
                return Err(MediaTrackerError::retryable("provider is down"));
            }
            Ok(())
        }
    }

    async fn connect_flaky(
        ctx: &AppContext,
        uid: Uuid,
        name: &str,
        down: bool,
    ) -> (Uuid, Arc<FlakyTracker>) {
        let tracker = Arc::new(FlakyTracker {
            down,
            sent: Default::default(),
        });
        let addon =
            crate::integration_test::register_media_tracker(ctx, name, tracker.clone())
                .await;
        let row = UserMediaTracker::new(
            uid,
            addon.id,
            Default::default(),
            vec![MediaTrackerEventKind::MarkPlayed],
        );
        row.upsert(&ctx.db)
            .await
            .unwrap();
        (row.id, tracker)
    }

    /// With two history trackers, a play mark one of them failed is retried
    /// on that one only: the other already recorded the play.
    #[tokio::test]
    async fn a_retried_mark_goes_only_to_the_tracker_that_failed() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (_, up) = connect_flaky(ctx, uid, "up", false).await;
        let (down_id, down) = connect_flaky(ctx, uid, "down", true).await;
        let media = crate::integration_test::seed_movie(ctx).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };
        let sent = |t: &FlakyTracker| {
            t.sent
                .load(std::sync::atomic::Ordering::SeqCst)
        };

        let failed = sub
            .deliver(uid, media.id, &MediaTrackerEvent::MarkPlayed, None)
            .await
            .unwrap();
        assert_eq!(failed, vec![down_id]);

        let failed = sub
            .deliver(uid, media.id, &MediaTrackerEvent::MarkPlayed, Some(&failed))
            .await
            .unwrap();
        assert_eq!(failed, vec![down_id]);
        assert_eq!(
            sent(&up),
            1,
            "a tracker that took the mark is not sent it again"
        );
        assert_eq!(sent(&down), 2);
    }

    /// Counts what it is sent, and says another app reported the item when
    /// `reported`.
    struct DeferTracker {
        reported: bool,
        paused: std::sync::atomic::AtomicBool,
        scrobbled: std::sync::atomic::AtomicUsize,
        pushed: std::sync::Mutex<Vec<chrono::DateTime<chrono::Utc>>>,
    }

    impl AddonKind for DeferTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl MediaTrackerAddon for DeferTracker {
        fn capabilities(&self) -> MediaTrackerCapabilities {
            MediaTrackerCapabilities {
                supported_events: vec![
                    MediaTrackerEventKind::PlaybackStart,
                    MediaTrackerEventKind::PlaybackStop,
                    MediaTrackerEventKind::MarkPlayed,
                ],
                deferred_push: true,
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
            self.scrobbled
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn already_reported(
            &self,
            _target: &MediaTrackerTarget,
            _since: chrono::DateTime<chrono::Utc>,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<bool> {
            Ok(self.reported)
        }

        async fn already_paused(
            &self,
            _target: &MediaTrackerTarget,
            _since: chrono::DateTime<chrono::Utc>,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<bool> {
            Ok(self
                .paused
                .load(std::sync::atomic::Ordering::SeqCst))
        }

        async fn push_watch(
            &self,
            _target: &MediaTrackerTarget,
            watched_at: chrono::DateTime<chrono::Utc>,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<()> {
            self.pushed
                .lock()
                .unwrap()
                .push(watched_at);
            Ok(())
        }
    }

    /// A connection that defers its pushes, and the movie it is told about.
    async fn connect_deferring(
        ctx: &AppContext,
        reported: bool,
    ) -> (Arc<DeferTracker>, UserMediaTracker, db::Media) {
        let tracker = Arc::new(DeferTracker {
            reported,
            paused: Default::default(),
            scrobbled: Default::default(),
            pushed: Default::default(),
        });
        let addon = crate::integration_test::register_media_tracker(
            ctx,
            "defer",
            tracker.clone(),
        )
        .await;
        let row = UserMediaTracker::new(
            user_id(ctx).await,
            addon.id,
            Default::default(),
            vec![
                MediaTrackerEventKind::PlaybackStart,
                MediaTrackerEventKind::PlaybackStop,
                MediaTrackerEventKind::MarkPlayed,
            ],
        );
        row.upsert(&ctx.db)
            .await
            .unwrap();
        UserMediaTracker::set_defer_minutes(&ctx.db, row.id, 5)
            .await
            .unwrap();
        let media = crate::integration_test::seed_movie(ctx).await;
        (tracker, row, media)
    }

    fn finished(ctx: &AppContext, user_id: Uuid, media: &db::Media) -> Event {
        let _ = ctx;
        Event::PlaybackStopped(crate::signals::PlaybackContext {
            user_id,
            media_id: media.id,
            position_ticks: 1000,
            played: true,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_finished_watch_is_held_and_sent_once_it_is_due() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (tracker, row, media) = connect_deferring(ctx, false).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };
        let sent = |t: &DeferTracker| {
            t.pushed
                .lock()
                .unwrap()
                .len()
        };

        sub.handle(Event::PlaybackStarted(crate::signals::PlaybackContext {
            user_id: uid,
            media_id: media.id,
            ..Default::default()
        }))
        .await
        .unwrap();
        sub.handle(finished(ctx, uid, &media))
            .await
            .unwrap();
        let held_at = chrono::Utc::now().naive_utc();

        assert_eq!(
            tracker
                .scrobbled
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "nothing is scrobbled while the connection defers"
        );
        assert_eq!(sent(&tracker), 0);
        send_deferred(ctx, held_at + chrono::Duration::minutes(1)).await;
        assert_eq!(sent(&tracker), 0, "not due yet");

        send_deferred(ctx, held_at + chrono::Duration::minutes(6)).await;
        assert_eq!(sent(&tracker), 1);
        assert!(
            (tracker
                .pushed
                .lock()
                .unwrap()[0]
                .naive_utc()
                - held_at)
                .num_seconds()
                .abs()
                < 5,
            "sent with the time it was watched, not the time it was sent"
        );
        send_deferred(ctx, held_at + chrono::Duration::minutes(60)).await;
        assert_eq!(sent(&tracker), 1, "sent once");
        assert!(
            db::DeferredWatch::next_due(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        let _ = row;
    }

    fn stopped_at(user_id: Uuid, media: &db::Media, position_ticks: i64) -> Event {
        Event::PlaybackStopped(crate::signals::PlaybackContext {
            user_id,
            media_id: media.id,
            position_ticks,
            played: false,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_resume_point_is_held_and_sent_unless_another_app_has_one() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (tracker, _row, media) = connect_deferring(ctx, false).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };
        let later = chrono::Utc::now().naive_utc() + chrono::Duration::minutes(6);
        let sent = |t: &DeferTracker| {
            t.scrobbled
                .load(std::sync::atomic::Ordering::SeqCst)
        };

        sub.handle(stopped_at(uid, &media, 5000))
            .await
            .unwrap();
        assert_eq!(sent(&tracker), 0, "held, not sent at once");
        send_deferred(ctx, later).await;
        assert_eq!(sent(&tracker), 1);
        assert!(
            tracker
                .pushed
                .lock()
                .unwrap()
                .is_empty(),
            "a resume point is not a watch"
        );

        tracker
            .paused
            .store(true, std::sync::atomic::Ordering::SeqCst);
        sub.handle(stopped_at(uid, &media, 6000))
            .await
            .unwrap();
        send_deferred(ctx, later + chrono::Duration::minutes(10)).await;
        assert_eq!(sent(&tracker), 1, "another app already has a resume point");
    }

    #[tokio::test]
    async fn a_resume_point_never_replaces_a_finished_watch() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (tracker, _row, media) = connect_deferring(ctx, false).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };

        sub.handle(finished(ctx, uid, &media))
            .await
            .unwrap();
        sub.handle(stopped_at(uid, &media, 5000))
            .await
            .unwrap();
        send_deferred(
            ctx,
            chrono::Utc::now().naive_utc() + chrono::Duration::minutes(6),
        )
        .await;

        assert_eq!(
            tracker
                .pushed
                .lock()
                .unwrap()
                .len(),
            1
        );
    }

    /// An app syncing a watch it made offline starts and stops the playback
    /// in a moment, at the end of the item.
    #[tokio::test]
    async fn a_synced_offline_watch_is_left_out_only_when_asked() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (tracker, row, media) = connect_deferring(ctx, false).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };
        let later = chrono::Utc::now().naive_utc() + chrono::Duration::minutes(6);
        let hour = 36_000_000_000;
        let started = || {
            Event::PlaybackStarted(crate::signals::PlaybackContext {
                user_id: uid,
                media_id: media.id,
                ..Default::default()
            })
        };
        let finished_at_the_end = || {
            Event::PlaybackStopped(crate::signals::PlaybackContext {
                user_id: uid,
                media_id: media.id,
                position_ticks: hour,
                played: true,
                ..Default::default()
            })
        };
        let pushed = |t: &DeferTracker| {
            t.pushed
                .lock()
                .unwrap()
                .len()
        };

        // Off: a sync is a watch like any other.
        sub.handle(started())
            .await
            .unwrap();
        sub.handle(finished_at_the_end())
            .await
            .unwrap();
        send_deferred(ctx, later).await;
        assert_eq!(pushed(&tracker), 1);

        UserMediaTracker::set_skip_syncs(&ctx.db, row.id, true)
            .await
            .unwrap();
        sub.handle(started())
            .await
            .unwrap();
        sub.handle(finished_at_the_end())
            .await
            .unwrap();
        // The mark that comes with the sync is part of it.
        sub.handle(Event::MarkPlayed(MarkPlayedInfo {
            user_id: uid,
            media_id: media.id,
        }))
        .await
        .unwrap();
        send_deferred(ctx, later + chrono::Duration::minutes(10)).await;
        assert_eq!(pushed(&tracker), 1, "the sync is left out");

        // A stop with no start, or one that took as long as the item moved, is a watch.
        sub.handle(finished_at_the_end())
            .await
            .unwrap();
        send_deferred(ctx, later + chrono::Duration::minutes(20)).await;
        assert_eq!(pushed(&tracker), 2);
    }

    #[tokio::test]
    async fn a_watch_another_app_reported_is_not_sent() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (tracker, _row, media) = connect_deferring(ctx, true).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };

        sub.handle(finished(ctx, uid, &media))
            .await
            .unwrap();
        send_deferred(
            ctx,
            chrono::Utc::now().naive_utc() + chrono::Duration::minutes(6),
        )
        .await;

        assert!(
            tracker
                .pushed
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(
            db::DeferredWatch::next_due(&ctx.db)
                .await
                .unwrap()
                .is_none(),
            "a skipped watch is not held again"
        );
    }

    #[tokio::test]
    async fn an_unmarked_item_is_no_longer_held() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (tracker, _row, media) = connect_deferring(ctx, false).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };

        sub.handle(finished(ctx, uid, &media))
            .await
            .unwrap();
        sub.handle(Event::MarkUnplayed(crate::signals::MarkUnplayedInfo {
            user_id: uid,
            media_id: media.id,
            ..Default::default()
        }))
        .await
        .unwrap();
        send_deferred(
            ctx,
            chrono::Utc::now().naive_utc() + chrono::Duration::minutes(6),
        )
        .await;

        assert!(
            tracker
                .pushed
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_held_watch_is_stored_and_dropped_with_the_connection() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let uid = user_id(ctx).await;
        let (_tracker, row, media) = connect_deferring(ctx, false).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };

        sub.handle(finished(ctx, uid, &media))
            .await
            .unwrap();
        assert!(
            db::DeferredWatch::next_due(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );

        UserMediaTracker::delete(&ctx.db, row.id)
            .await
            .unwrap();
        assert!(
            db::DeferredWatch::next_due(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
    }

    fn remote(
        ids: db::ExternalIds,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> RemoteWatch {
        RemoteWatch {
            provider_id: None,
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

    /// A history the provider read in full.
    fn all(watches: Vec<RemoteWatch>) -> RemoteHistory {
        RemoteHistory {
            watches,
            complete: true,
        }
    }

    fn paused_at(ids: db::ExternalIds, seconds: i64) -> RemoteWatch {
        RemoteWatch {
            provider_id: None,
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
                marked_unplayed: 0,
                unmatched: 1,
                unchanged: false,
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
    async fn a_rerun_of_an_unchanged_history_writes_nothing() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        crate::integration_test::seed_episode(ctx).await;
        let user = test_user(ctx).await;
        let watches = vec![
            the_wire_episode(1),
            paused_at(
                movie
                    .external_ids
                    .clone(),
                600,
            ),
            the_wire_episode(9),
        ];
        let first = apply_remote_watches(ctx, &user, &watches)
            .await
            .unwrap();
        assert_eq!(
            first,
            ImportSummary {
                marked_played: 1,
                positions_restored: 1,
                marked_unplayed: 0,
                unmatched: 1,
                unchanged: false,
            }
        );

        // Every write to the tables an import touches lands in `writes`.
        sqlx::raw_sql(
            "CREATE TABLE writes (n INTEGER);
             CREATE TRIGGER ums_i AFTER INSERT ON user_media_state BEGIN INSERT INTO writes VALUES (1); END;
             CREATE TRIGGER ums_u AFTER UPDATE ON user_media_state BEGIN INSERT INTO writes VALUES (1); END;
             CREATE TRIGGER ums_d AFTER DELETE ON user_media_state BEGIN INSERT INTO writes VALUES (1); END;
             CREATE TRIGGER media_u AFTER UPDATE ON media BEGIN INSERT INTO writes VALUES (1); END;",
        )
        .execute(&ctx.db)
        .await
        .unwrap();
        let again = apply_remote_watches(ctx, &user, &watches)
            .await
            .unwrap();
        let writes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM writes")
            .fetch_one(&ctx.db)
            .await
            .unwrap();

        assert_eq!(
            again,
            ImportSummary {
                marked_played: 0,
                positions_restored: 0,
                marked_unplayed: 0,
                unmatched: 1,
                unchanged: false,
            }
        );
        assert_eq!(writes, 0);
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

    /// An item that is played here but has no play date at all (an older
    /// import that only had a play count, say) takes the tracker's date, so
    /// date-based rules can see it. The play count is left as it is.
    #[tokio::test]
    async fn a_played_item_with_no_date_takes_the_tracker_date() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let user = test_user(ctx).await;
        let mut state = state_of(ctx, &movie).await;
        state.play_count = 2;
        state.played_at = None;
        state.last_played_at = None;
        state
            .save(&ctx.db)
            .await
            .unwrap();
        let watch = remote(
            movie
                .external_ids
                .clone(),
            None,
            None,
        );

        let summary = apply_remote_watches(ctx, &user, std::slice::from_ref(&watch))
            .await
            .unwrap();

        assert_eq!(summary.marked_played, 0);
        let state = state_of(ctx, &movie).await;
        assert_eq!(state.play_count, 2);
        assert_eq!(state.played_at, watch.watched_at);
        assert_eq!(state.last_played_at, watch.watched_at);
    }

    /// A date already here came from a real play and is never replaced.
    #[tokio::test]
    async fn an_existing_play_date_is_never_overwritten() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let user = test_user(ctx).await;
        let local = chrono::NaiveDate::from_ymd_opt(2025, 6, 7)
            .and_then(|d| d.and_hms_opt(8, 9, 10));
        let mut state = state_of(ctx, &movie).await;
        state.play_count = 1;
        state.played_at = None;
        state.last_played_at = local;
        state
            .save(&ctx.db)
            .await
            .unwrap();

        apply_remote_watches(
            ctx,
            &user,
            &[remote(
                movie
                    .external_ids
                    .clone(),
                None,
                None,
            )],
        )
        .await
        .unwrap();

        let state = state_of(ctx, &movie).await;
        assert_eq!(state.play_count, 1);
        assert_eq!(state.played_at, None);
        assert_eq!(state.last_played_at, local);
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
        ) -> MediaTrackerResult<RemoteHistory> {
            if creds.get_str("token") != Some("new") {
                return Err(crate::addons::media_tracker::MediaTrackerError::reauth(
                    "imported with the old token",
                ));
            }
            Ok(all(vec![remote(
                db::ExternalIds {
                    tmdb: Some(949),
                    ..Default::default()
                },
                None,
                None,
            )]))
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

    fn the_wire_episode(episode: i64) -> RemoteWatch {
        remote(
            db::ExternalIds {
                tvdb: Some(79126),
                ..Default::default()
            },
            Some(1),
            Some(episode),
        )
    }

    #[tokio::test]
    async fn an_imported_finished_season_marks_the_season_and_series_played() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let episode = crate::integration_test::seed_episode(ctx).await;
        let user = test_user(ctx).await;

        apply_remote_watches(ctx, &user, &[the_wire_episode(1)])
            .await
            .unwrap();

        let at = chrono::NaiveDate::from_ymd_opt(2024, 1, 2)
            .and_then(|d| d.and_hms_opt(3, 4, 5));
        let episode_state = state_of(ctx, &episode).await;
        assert_eq!(episode_state.played_at, at);
        assert_eq!(episode_state.last_played_at, at);
        for parent in [episode.parent_id, episode.grandparent_id] {
            let parent = db::Media::get_by_id(&ctx.db, &parent.unwrap())
                .await
                .unwrap()
                .unwrap();
            let state = state_of(ctx, &parent).await;
            assert_eq!(state.play_count, 1, "{:?} not played", parent.kind);
            assert_eq!(state.played_at, at);
        }
    }

    #[tokio::test]
    async fn each_show_is_looked_up_once_and_a_missing_one_stays_unmatched() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        crate::integration_test::seed_episode(ctx).await;
        let user = test_user(ctx).await;
        let missing = |episode| {
            remote(
                db::ExternalIds {
                    tvdb: Some(1),
                    ..Default::default()
                },
                Some(1),
                Some(episode),
            )
        };

        let summary = apply_remote_watches(
            ctx,
            &user,
            &[
                missing(1),
                the_wire_episode(1),
                missing(2),
                the_wire_episode(2),
            ],
        )
        .await
        .unwrap();

        assert_eq!(
            summary,
            ImportSummary {
                marked_played: 1,
                positions_restored: 0,
                marked_unplayed: 0,
                unmatched: 3,
                unchanged: false,
            }
        );
    }

    #[tokio::test]
    async fn an_import_never_brings_back_a_removed_connection() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon = crate::integration_test::register_media_tracker(
            ctx,
            "importer",
            Arc::new(ImportingTracker),
        )
        .await;
        let tracker = UserMediaTracker::new(
            user_id(ctx).await,
            addon.id,
            remux_utils::Secret::new(serde_json::json!({ "token": "old" })),
            vec![],
        );
        tracker
            .upsert(&ctx.db)
            .await
            .unwrap();
        UserMediaTracker::delete(&ctx.db, tracker.id)
            .await
            .unwrap();

        let summary = import_history(ctx, &tracker)
            .await
            .unwrap();

        assert_eq!(summary, ImportSummary::default());
        assert!(
            UserMediaTracker::get(&ctx.db, tracker.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Rotates its refresh token like Trakt: the first refresh of "old" wins,
    /// any later one with "old" is refused.
    #[derive(Default)]
    struct RotatingTracker {
        refreshes: std::sync::atomic::AtomicUsize,
    }

    impl AddonKind for RotatingTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl MediaTrackerAddon for RotatingTracker {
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
            creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<MediaTrackerCredentials> {
            if creds.get_str("token") != Some("old") {
                return Ok(creds.clone());
            }
            let seen = self
                .refreshes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Leave room for a second caller to race in.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if seen > 0 {
                return Err(MediaTrackerError::reauth("refresh token already used"));
            }
            Ok(remux_utils::Secret::new(
                serde_json::json!({ "token": "new" }),
            ))
        }

        async fn import_history(
            &self,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<RemoteHistory> {
            Ok(all(vec![]))
        }
    }

    #[tokio::test]
    async fn concurrent_imports_refresh_a_rotating_token_once() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let tracker_addon = Arc::new(RotatingTracker::default());
        let addon = crate::integration_test::register_media_tracker(
            ctx,
            "rotating",
            tracker_addon.clone(),
        )
        .await;
        let tracker = UserMediaTracker::new(
            user_id(ctx).await,
            addon.id,
            remux_utils::Secret::new(serde_json::json!({ "token": "old" })),
            vec![],
        );
        tracker
            .upsert(&ctx.db)
            .await
            .unwrap();

        // Both start from the same stale snapshot holding "old".
        let (a, b) =
            tokio::join!(import_history(ctx, &tracker), import_history(ctx, &tracker));

        a.unwrap();
        b.unwrap();
        assert_eq!(
            tracker_addon
                .refreshes
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let stored = UserMediaTracker::get(&ctx.db, tracker.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, MediaTrackerStatus::Connected);
        assert_eq!(
            stored
                .credentials
                .get_str("token"),
            Some("new")
        );
    }

    /// Reports `marker` as its activity, hands back one watch for Heat, and
    /// fails every delivery with a retryable error. Counts what it is asked.
    #[derive(Default)]
    struct CountingTracker {
        marker: std::sync::Mutex<Option<String>>,
        imports: std::sync::atomic::AtomicUsize,
        events: std::sync::atomic::AtomicUsize,
        fail: bool,
        marker_fails: std::sync::atomic::AtomicBool,
    }

    impl AddonKind for CountingTracker {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl MediaTrackerAddon for CountingTracker {
        fn capabilities(&self) -> MediaTrackerCapabilities {
            MediaTrackerCapabilities {
                history_import: true,
                supported_events: vec![
                    MediaTrackerEventKind::PlaybackStart,
                    MediaTrackerEventKind::PlaybackStop,
                    MediaTrackerEventKind::MarkPlayed,
                ],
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
            self.events
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                return Err(MediaTrackerError::retryable("provider is down"));
            }
            Ok(())
        }

        async fn activity_marker(
            &self,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<Option<String>> {
            if self
                .marker_fails
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(MediaTrackerError::retryable("activity check is down"));
            }
            Ok(self
                .marker
                .lock()
                .unwrap()
                .clone())
        }

        async fn import_history(
            &self,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<RemoteHistory> {
            self.imports
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(all(vec![remote(
                db::ExternalIds {
                    tmdb: Some(949),
                    ..Default::default()
                },
                None,
                None,
            )]))
        }
    }

    async fn connect_counting(
        ctx: &AppContext,
        tracker: Arc<CountingTracker>,
    ) -> UserMediaTracker {
        let addon =
            crate::integration_test::register_media_tracker(ctx, "counting", tracker)
                .await;
        let row = UserMediaTracker::new(
            user_id(ctx).await,
            addon.id,
            Default::default(),
            vec![
                MediaTrackerEventKind::PlaybackStart,
                MediaTrackerEventKind::PlaybackStop,
                MediaTrackerEventKind::MarkPlayed,
            ],
        );
        row.upsert(&ctx.db)
            .await
            .unwrap();
        row
    }

    #[tokio::test]
    async fn a_tracker_with_no_new_activity_is_not_read_again() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        crate::integration_test::seed_movie(ctx).await;
        let tracker = Arc::new(CountingTracker::default());
        *tracker
            .marker
            .lock()
            .unwrap() = Some("a".into());
        let row = connect_counting(ctx, tracker.clone()).await;
        let imports = || {
            tracker
                .imports
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let reload = || async {
            UserMediaTracker::get(&ctx.db, row.id)
                .await
                .unwrap()
                .unwrap()
        };

        let first = import_history(ctx, &reload().await)
            .await
            .unwrap();
        assert!(!first.unchanged);
        assert_eq!(imports(), 1);
        assert_eq!(
            reload()
                .await
                .activity_marker
                .as_deref(),
            Some("a")
        );

        let quiet = import_history(ctx, &reload().await)
            .await
            .unwrap();
        assert!(quiet.unchanged);
        assert_eq!(imports(), 1);

        *tracker
            .marker
            .lock()
            .unwrap() = Some("b".into());
        import_history(ctx, &reload().await)
            .await
            .unwrap();
        assert_eq!(imports(), 2);

        // Still quiet a day later: read in full anyway, for items added since.
        let day_ago = chrono::Utc::now().naive_utc() - chrono::Duration::hours(25);
        UserMediaTracker::set_imported(&ctx.db, row.id, Some("b"), day_ago)
            .await
            .unwrap();
        import_history(ctx, &reload().await)
            .await
            .unwrap();
        assert_eq!(imports(), 3);
    }

    #[tokio::test]
    async fn a_failed_activity_check_imports_in_full() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        crate::integration_test::seed_movie(ctx).await;
        let tracker = Arc::new(CountingTracker::default());
        *tracker
            .marker
            .lock()
            .unwrap() = Some("a".into());
        let row = connect_counting(ctx, tracker.clone()).await;
        let reload = || async {
            UserMediaTracker::get(&ctx.db, row.id)
                .await
                .unwrap()
                .unwrap()
        };
        import_history(ctx, &reload().await)
            .await
            .unwrap();

        tracker
            .marker_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let summary = import_history(ctx, &reload().await)
            .await
            .unwrap();
        assert!(!summary.unchanged);
        assert_eq!(
            tracker
                .imports
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        let stored = reload().await;
        assert_eq!(stored.activity_marker, None);
        assert_eq!(stored.last_error, None);
    }

    #[tokio::test]
    async fn imported_plays_are_never_pushed_back() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = crate::integration_test::seed_movie(ctx).await;
        let tracker = Arc::new(CountingTracker::default());
        let row = connect_counting(ctx, tracker.clone()).await;

        let summary = import_history(ctx, &row)
            .await
            .unwrap();
        // Deliveries run on their own tasks; give one the chance to.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        assert_eq!(summary.marked_played, 1);
        assert_eq!(
            state_of(ctx, &movie)
                .await
                .play_count,
            1
        );
        assert_eq!(
            tracker
                .events
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn a_failed_scrobble_is_recorded_and_dropped_but_a_mark_or_finish_is_retried()
    {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let media = crate::integration_test::seed_movie(ctx).await;
        let tracker = Arc::new(CountingTracker {
            fail: true,
            ..Default::default()
        });
        let row = connect_counting(ctx, tracker.clone()).await;
        let uid = user_id(ctx).await;
        let sub = MediaTrackerSubscriber { ctx: ctx.clone() };

        let scrobble = sub
            .deliver(
                uid,
                media.id,
                &MediaTrackerEvent::PlaybackStart { position_ticks: 0 },
                None,
            )
            .await
            .unwrap();
        let mark = sub
            .deliver(uid, media.id, &MediaTrackerEvent::MarkPlayed, None)
            .await
            .unwrap();
        let stop = |played| MediaTrackerEvent::PlaybackStop {
            position_ticks: 0,
            played,
        };
        let abandoned = sub
            .deliver(uid, media.id, &stop(false), None)
            .await
            .unwrap();
        let finished = sub
            .deliver(uid, media.id, &stop(true), None)
            .await
            .unwrap();

        assert!(scrobble.is_empty(), "a late scrobble is worse than none");
        assert!(abandoned.is_empty());
        assert_eq!(mark, vec![row.id], "a played mark is worth retrying");
        // Nothing else tells the tracker a finished item was watched.
        assert_eq!(finished, vec![row.id]);
        let stored = UserMediaTracker::get(&ctx.db, row.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            stored
                .last_error
                .is_some()
        );
        assert_eq!(stored.status, MediaTrackerStatus::Connected);
    }

    /// Hands back whatever `watched` holds at the time of the import, with no
    /// activity marker, so every import reads it in full.
    #[derive(Default)]
    struct ScriptedHistory {
        watched: std::sync::Mutex<Vec<RemoteWatch>>,
        /// Report the history as read only in part.
        cut_short: std::sync::atomic::AtomicBool,
    }

    impl AddonKind for ScriptedHistory {
        fn id(&self) -> &'static str {
            "scripted"
        }
    }

    #[async_trait]
    impl MediaTrackerAddon for ScriptedHistory {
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

        async fn import_history(
            &self,
            _creds: &MediaTrackerCredentials,
            _ctx: &MediaTrackerCtx,
        ) -> MediaTrackerResult<RemoteHistory> {
            Ok(RemoteHistory {
                watches: self
                    .watched
                    .lock()
                    .unwrap()
                    .clone(),
                complete: !self
                    .cut_short
                    .load(std::sync::atomic::Ordering::SeqCst),
            })
        }
    }

    struct Mirrored {
        tracker: Arc<ScriptedHistory>,
        row: UserMediaTracker,
        heat: db::Media,
        local_only: db::Media,
        episode: db::Media,
    }

    impl Mirrored {
        /// Heat and an episode of The Wire are on the tracker; a second movie
        /// is played only here, never on the tracker.
        async fn new(ctx: &AppContext, mirror: bool) -> Self {
            let heat = crate::integration_test::seed_movie(ctx).await;
            let episode = crate::integration_test::seed_episode(ctx).await;
            let mut local_only = db::Media {
                title: "Ronin".into(),
                kind: db::MediaKind::Movie,
                external_ids: db::ExternalIds {
                    tmdb: Some(8195),
                    ..Default::default()
                },
                ..Default::default()
            };
            local_only
                .save(&ctx.db)
                .await
                .unwrap();
            local_only
                .mark_played(&ctx.db, &test_user(ctx).await, true, None)
                .await
                .unwrap();
            let tracker = Arc::new(ScriptedHistory::default());
            let addon = crate::integration_test::register_media_tracker(
                ctx,
                "scripted",
                tracker.clone(),
            )
            .await;
            let row = UserMediaTracker::new(
                user_id(ctx).await,
                addon.id,
                Default::default(),
                Vec::new(),
            );
            row.upsert(&ctx.db)
                .await
                .unwrap();
            UserMediaTracker::set_mirror_unwatched(&ctx.db, row.id, mirror)
                .await
                .unwrap();
            let this = Self {
                tracker,
                row,
                heat,
                local_only,
                episode,
            };
            this.on_tracker(&[this.heat_watch(), the_wire_watch()]);
            this
        }

        fn heat_watch(&self) -> RemoteWatch {
            remote(
                self.heat
                    .external_ids
                    .clone(),
                None,
                None,
            )
        }

        fn on_tracker(&self, watches: &[RemoteWatch]) {
            *self
                .tracker
                .watched
                .lock()
                .unwrap() = watches.to_vec();
        }

        async fn import(&self, ctx: &AppContext) -> ImportSummary {
            let row = UserMediaTracker::get(
                &ctx.db,
                self.row
                    .id,
            )
            .await
            .unwrap()
            .unwrap();
            import_history(ctx, &row)
                .await
                .unwrap()
        }
    }

    fn the_wire_watch() -> RemoteWatch {
        remote(
            db::ExternalIds {
                tvdb: Some(79126),
                ..Default::default()
            },
            Some(1),
            Some(1),
        )
    }

    async fn played(ctx: &AppContext, media: &db::Media) -> bool {
        state_of(ctx, media)
            .await
            .play_count
            > 0
    }

    #[tokio::test]
    async fn an_item_unwatched_on_the_tracker_is_unplayed_but_a_local_play_never_is() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let m = Mirrored::new(ctx, true).await;

        let first = m
            .import(ctx)
            .await;
        assert_eq!(first.marked_played, 2);
        assert_eq!(first.marked_unplayed, 0);

        // Heat is un-marked on the tracker (which still has another movie, not
        // in this library). The movie played only here was never on it, so it
        // is not a candidate however often this runs.
        m.on_tracker(&[
            the_wire_watch(),
            remote(
                db::ExternalIds {
                    tmdb: Some(1),
                    ..Default::default()
                },
                None,
                None,
            ),
        ]);
        let second = m
            .import(ctx)
            .await;
        assert_eq!(second.marked_unplayed, 1);
        assert!(!played(ctx, &m.heat).await);
        assert!(
            played(ctx, &m.local_only).await,
            "a play made only here is never undone"
        );
        assert!(played(ctx, &m.episode).await);

        let third = m
            .import(ctx)
            .await;
        assert_eq!(third.marked_unplayed, 0);
        assert!(played(ctx, &m.local_only).await);

        // A sign-in, maybe to another account, forgets the old account's list.
        m.row
            .upsert(&ctx.db)
            .await
            .unwrap();
        assert!(
            UserMediaTracker::imported_items(
                &ctx.db,
                m.row
                    .id
            )
            .await
            .unwrap()
            .is_empty()
        );
    }

    #[tokio::test]
    async fn unwatched_items_are_not_mirrored_unless_turned_on() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let m = Mirrored::new(ctx, false).await;
        m.import(ctx)
            .await;
        m.on_tracker(&[the_wire_watch()]);

        assert_eq!(
            m.import(ctx)
                .await
                .marked_unplayed,
            0
        );
        assert!(played(ctx, &m.heat).await);
        assert!(
            UserMediaTracker::imported_items(
                &ctx.db,
                m.row
                    .id
            )
            .await
            .unwrap()
            .is_empty(),
            "nothing is recorded while it is off"
        );
    }

    #[tokio::test]
    async fn an_item_played_here_since_the_last_import_is_not_unplayed() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let m = Mirrored::new(ctx, true).await;
        m.import(ctx)
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        m.heat
            .mark_played(&ctx.db, &test_user(ctx).await, true, None)
            .await
            .unwrap();
        m.on_tracker(&[
            the_wire_watch(),
            remote(
                db::ExternalIds {
                    tmdb: Some(1),
                    ..Default::default()
                },
                None,
                None,
            ),
        ]);

        assert_eq!(
            m.import(ctx)
                .await
                .marked_unplayed,
            0
        );
        assert!(played(ctx, &m.heat).await);
    }

    #[tokio::test]
    async fn a_kind_the_tracker_stops_reporting_altogether_is_left_played() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let m = Mirrored::new(ctx, true).await;
        m.import(ctx)
            .await;

        // No episodes at all, e.g. shows sent without their seasons.
        m.on_tracker(&[m.heat_watch()]);
        assert_eq!(
            m.import(ctx)
                .await
                .marked_unplayed,
            0
        );
        assert!(played(ctx, &m.episode).await);

        // Still remembered: once episodes come back without this one, it goes.
        m.on_tracker(&[
            m.heat_watch(),
            remote(
                db::ExternalIds {
                    tvdb: Some(79126),
                    ..Default::default()
                },
                Some(1),
                Some(2),
            ),
        ]);
        assert_eq!(
            m.import(ctx)
                .await
                .marked_unplayed,
            1
        );
        assert!(!played(ctx, &m.episode).await);
        assert!(played(ctx, &m.heat).await);
    }

    #[tokio::test]
    async fn an_import_read_only_in_part_unplays_nothing() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let m = Mirrored::new(ctx, true).await;
        m.import(ctx)
            .await;

        // Heat is past the cut, not un-marked: the list is missing it, and
        // still reports movies.
        m.tracker
            .cut_short
            .store(true, std::sync::atomic::Ordering::SeqCst);
        m.on_tracker(&[
            the_wire_watch(),
            remote(
                db::ExternalIds {
                    tmdb: Some(1),
                    ..Default::default()
                },
                None,
                None,
            ),
        ]);
        assert_eq!(
            m.import(ctx)
                .await
                .marked_unplayed,
            0
        );
        assert!(played(ctx, &m.heat).await);

        // The list from the last full read is kept, so a full read without
        // Heat still un-plays it.
        m.tracker
            .cut_short
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            m.import(ctx)
                .await
                .marked_unplayed,
            1
        );
        assert!(!played(ctx, &m.heat).await);
    }

    #[tokio::test]
    async fn an_item_still_on_the_tracker_that_no_longer_matches_is_left_played() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let m = Mirrored::new(ctx, true).await;
        let heat = RemoteWatch {
            provider_id: Some("1".into()),
            ..m.heat_watch()
        };
        m.on_tracker(&[heat.clone(), the_wire_watch()]);
        assert_eq!(
            m.import(ctx)
                .await
                .marked_played,
            2
        );

        // Still watched there, but its ids no longer match the library.
        m.on_tracker(&[
            RemoteWatch {
                ids: db::ExternalIds {
                    tmdb: Some(1),
                    ..Default::default()
                },
                ..heat
            },
            the_wire_watch(),
        ]);
        let second = m
            .import(ctx)
            .await;
        assert_eq!(second.unmatched, 1);
        assert_eq!(second.marked_unplayed, 0);
        assert!(played(ctx, &m.heat).await);
    }
}
