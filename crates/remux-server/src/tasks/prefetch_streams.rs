//! Refreshes stream lists ahead of time for the items a user is likely to
//! open next, so opening them doesn't wait on the stream addons.
//!
//! Everything goes through [`crate::addons::AddonService::refresh_streams`]:
//! its per-item lock and per-(item, addon) freshness check mean an item that
//! is still fresh costs no addon call, and a prefetch racing a real open of
//! the same item shares one fetch with it.

use anyhow::Result;
use async_trait::async_trait;
use futures::StreamExt;
use std::{collections::HashSet, sync::Arc, time::Instant};
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::{
    AppContext, db,
    signals::{Event, EventType, Subscriber},
};

/// Next Up episodes and Continue Watching items taken per user, each.
const PER_USER: usize = 3;
/// Items refreshed per run, across all users.
const RUN_CAP: usize = 40;
/// Only users who played something this recently are prefetched for.
const ACTIVE_DAYS: i64 = 30;

/// Prefetches in flight at once, task and playback hook together. Each one
/// already asks the user's addons in parallel, so this stays small.
const CONCURRENCY: usize = 2;
static PREFETCH_PERMITS: Semaphore = Semaphore::const_new(CONCURRENCY);

pub struct PrefetchStreamsTask;

#[async_trait]
impl Task for PrefetchStreamsTask {
    fn key(&self) -> &str {
        "PrefetchStreams"
    }

    fn name(&self) -> &str {
        "Prefetch Streams"
    }

    fn description(&self) -> &str {
        "Refreshes the stream lists of the first few Next Up and Continue Watching items of every user who played something in the last 30 days, so opening them doesn't wait on addons. Items whose streams are still fresh are skipped. Works best with a stream list cache that outlives the schedule."
    }

    fn short_description(&self) -> &str {
        "Refreshes streams for each user's Next Up and Continue Watching"
    }

    fn category(&self) -> TaskCategory {
        TaskCategory::Library
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<LibraryChange> {
        let started = Instant::now();
        let targets = gather_targets(&ctx).await?;
        let total = targets.len();
        let mut runs = futures::stream::iter(targets)
            .map(|(user_id, media)| {
                let ctx = ctx.clone();
                async move { prefetch(&ctx, user_id, media).await }
            })
            .buffer_unordered(CONCURRENCY);
        let mut done = 0;
        while runs
            .next()
            .await
            .is_some()
        {
            done += 1;
            progress.report(done, total);
        }
        info!(items = total, elapsed = ?started.elapsed(), "streams prefetched");
        progress.set(100.0);
        Ok(LibraryChange::Unchanged)
    }
}

/// `(user, item)` pairs to refresh: per recently active user, the top of
/// their Next Up and of their Continue Watching, at most [`RUN_CAP`] in all.
/// Users are taken most recently active first, so the cap cuts the idlest.
async fn gather_targets(ctx: &AppContext) -> Result<Vec<(Uuid, db::Media)>> {
    let since = chrono::Utc::now().naive_utc() - chrono::Duration::days(ACTIVE_DAYS);
    let active: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM user_media_state WHERE last_played_at >= ? \
         GROUP BY user_id ORDER BY MAX(last_played_at) DESC",
    )
    .bind(since)
    .fetch_all(&ctx.db)
    .await?;
    let users = db::User::get_by_ids(&ctx.db, &active).await?;

    let mut targets = Vec::new();
    for user_id in active {
        if targets.len() >= RUN_CAP {
            break;
        }
        let Some(user) = users
            .iter()
            .find(|u| u.id == user_id)
        else {
            continue;
        };
        if user.is_disabled() {
            continue;
        }
        let next_up = crate::api::shows::next_up_episodes(
            ctx,
            user_id,
            true,
            "1970-01-01 00:00:00",
        )
        .await?;
        let resume_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT s.media_id FROM user_media_state s \
             JOIN media m ON m.id = s.media_id \
             WHERE s.user_id = ? AND s.play_count = 0 AND s.playback_position > 0 \
             AND m.kind IN ('movie', 'episode') \
             ORDER BY s.last_played_at DESC LIMIT ?",
        )
        .bind(user_id)
        .bind(PER_USER as i64)
        .fetch_all(&ctx.db)
        .await?;
        let resume = db::Media::get_by_ids(&ctx.db, &resume_ids).await?;

        let mut seen = HashSet::new();
        let picked = next_up
            .into_iter()
            .map(|(media, _)| media)
            .take(PER_USER)
            .chain(resume)
            .filter(|m| seen.insert(m.id));
        for media in picked {
            if targets.len() >= RUN_CAP {
                break;
            }
            targets.push((user_id, media));
        }
    }
    Ok(targets)
}

/// Refreshes `media`'s streams as `user_id` would see them. A failure is
/// logged and dropped: a prefetch only saves time, it never decides anything.
async fn prefetch(ctx: &AppContext, user_id: Uuid, mut media: db::Media) {
    let Ok(_permit) = PREFETCH_PERMITS
        .acquire()
        .await
    else {
        return;
    };
    if let Err(e) = ctx
        .addons
        .refresh_streams(&mut media, ctx, Some(user_id))
        .await
    {
        warn!(title = %media.title, user = %user_id, error = %e, "stream prefetch failed");
    }
}

/// The episode after `episode` in its series, if it is released.
async fn next_episode(
    ctx: &AppContext,
    episode: &db::Media,
) -> Result<Option<db::Media>> {
    let (Some(series_id), Some(season), Some(idx)) =
        (episode.grandparent_id, episode.parent_idx, episode.idx)
    else {
        return Ok(None);
    };
    let mut qb = sqlx::QueryBuilder::new(
        "SELECT * FROM media WHERE kind = 'episode' AND grandparent_id = ",
    );
    qb.push_bind(series_id)
        .push(" AND (parent_idx > ")
        .push_bind(season)
        .push(" OR (parent_idx = ")
        .push_bind(season)
        .push(" AND idx > ")
        .push_bind(idx)
        .push("))");
    let config = db::Settings::get_config_or_default(&ctx.db).await;
    if let Some(t) = config.release_date_threshold() {
        db::media::push_release_date_filter(&mut qb, "media", t, true);
    }
    qb.push(" ORDER BY parent_idx, idx LIMIT 1");
    Ok(qb
        .build_query_as()
        .fetch_optional(&ctx.db)
        .await?)
}

/// After a user finishes an episode, refreshes the next one's streams for
/// them, when `prefetch_next_episode_streams` is on.
pub struct NextEpisodePrefetchSubscriber {
    pub ctx: AppContext,
}

#[async_trait]
impl Subscriber for NextEpisodePrefetchSubscriber {
    fn key(&self) -> &'static str {
        "next_episode_prefetch"
    }

    fn events(&self) -> &[EventType] {
        &[EventType::PlaybackStopped]
    }

    async fn handle(&self, event: Event) -> Result<()> {
        let Event::PlaybackStopped(stop) = event else {
            return Ok(());
        };
        if !stop.played {
            return Ok(());
        }
        let ctx = &self.ctx;
        if !db::Settings::get_config_or_default(&ctx.db)
            .await
            .prefetch_next_episode_streams
            .unwrap_or(false)
        {
            return Ok(());
        }
        let Some(episode) = db::Media::get_by_id(&ctx.db, &stop.media_id).await? else {
            return Ok(());
        };
        if episode.kind != db::MediaKind::Episode {
            return Ok(());
        }
        if let Some(next) = next_episode(ctx, &episode).await? {
            debug!(title = %next.title, user = %stop.user_id, "prefetching next episode streams");
            prefetch(ctx, stop.user_id, next).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addons::{
        Addon, AddonCapabilities, AddonPresetRef, AddonRuntime, ResourceType,
        StreamAddon,
    };
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// Stream addon that serves one URL and counts its calls.
    #[derive(Default)]
    struct CountingAddon {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl StreamAddon for CountingAddon {
        fn supports(&self, _media: &db::Media) -> bool {
            true
        }
        async fn get_streams(
            &self,
            _media: &db::Media,
            _ctx: &AppContext,
            _id_prefixes: Option<&[String]>,
        ) -> Result<Vec<crate::stream::StreamInfo>> {
            self.calls
                .fetch_add(1, SeqCst);
            Ok(vec![crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::http("http://a/x.mkv"),
                ..Default::default()
            }])
        }
    }

    /// One default stream addon as the only runtime.
    async fn counting_addon(ctx: &AppContext) -> Arc<CountingAddon> {
        let now = chrono::Utc::now().naive_utc();
        let row = Addon {
            id: crate::common::get_uuid(),
            name: "counting".into(),
            preset: AddonPresetRef {
                kind: "scripted".into(),
                config: serde_json::Value::Null.into(),
            },
            resources: vec![ResourceType::Stream],
            types: None,
            enabled: true,
            priority: 0,
            created_at: now,
            updated_at: now,
            system: false,
            is_default: true,
            http_redirect_stream: false,
            subtitle_extraction: false,
            probe_on_scan: false,
            service_filter: vec![],
        };
        row.insert(&ctx.db)
            .await
            .unwrap();
        let stub = Arc::new(CountingAddon::default());
        ctx.addons
            .replace_runtimes_for_test(vec![AddonRuntime {
                row,
                caps: AddonCapabilities {
                    stream: Some(stub.clone()),
                    ..Default::default()
                },
            }]);
        stub
    }

    async fn save(ctx: &AppContext, mut media: db::Media) -> db::Media {
        media
            .save(&ctx.db)
            .await
            .unwrap();
        media
    }

    /// A series with `episodes` released episodes in season 1, with ids of
    /// its own (fetch freshness is kept per process, per item).
    async fn series(ctx: &AppContext, episodes: i64) -> Vec<db::Media> {
        let series = save(
            ctx,
            db::Media {
                title: format!("Show {}", Uuid::new_v4()),
                kind: db::MediaKind::Series,
                external_ids: db::ExternalIds {
                    imdb: db::NonEmptyString::try_new(format!(
                        "tt-show-{}",
                        Uuid::new_v4()
                    ))
                    .ok(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        let season = save(
            ctx,
            db::Media {
                title: "Season 1".into(),
                kind: db::MediaKind::Season,
                parent_id: Some(series.id),
                grandparent_id: Some(series.id),
                idx: Some(1),
                ..Default::default()
            },
        )
        .await;
        let mut eps = Vec::new();
        for idx in 1..=episodes {
            eps.push(
                save(
                    ctx,
                    db::Media {
                        title: format!("Episode {idx}"),
                        kind: db::MediaKind::Episode,
                        parent_id: Some(season.id),
                        grandparent_id: Some(series.id),
                        parent_idx: Some(1),
                        idx: Some(idx),
                        released_at: Some(
                            chrono::NaiveDate::from_ymd_opt(2020, 1, idx as u32)
                                .unwrap()
                                .and_hms_opt(0, 0, 0)
                                .unwrap(),
                        ),
                        ..Default::default()
                    },
                )
                .await,
            );
        }
        eps
    }

    async fn user(ctx: &AppContext, name: &str) -> Uuid {
        let mut user =
            db::User::new_with_password(String::new(), name.into(), "pw", None)
                .unwrap();
        user.save(&ctx.db)
            .await
            .unwrap();
        user.id
    }

    async fn set_state(
        ctx: &AppContext,
        user_id: Uuid,
        media_id: Uuid,
        play_count: i64,
        position: i64,
    ) {
        sqlx::query(
            "INSERT INTO user_media_state \
             (user_id, media_id, play_count, playback_position, played_at, last_played_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(media_id)
        .bind(play_count)
        .bind(position)
        .bind(chrono::Utc::now().naive_utc())
        .bind(chrono::Utc::now().naive_utc())
        .execute(&ctx.db)
        .await
        .unwrap();
    }

    // N users, each one episode into their own show and halfway through a
    // movie of their own: one run refreshes each user's Next Up episode and
    // resume movie (2N addon calls), and a second run within the stream TTL
    // costs nothing.
    #[tokio::test]
    async fn run_refreshes_next_up_and_resume_once_per_ttl() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon = counting_addon(ctx).await;
        const N: usize = 5;
        for i in 0..N {
            let user_id = user(ctx, &format!("u{i}")).await;
            let eps = series(ctx, 4).await;
            set_state(ctx, user_id, eps[0].id, 1, 0).await;
            let movie = save(
                ctx,
                db::Media {
                    title: format!("Movie {i}"),
                    kind: db::MediaKind::Movie,
                    external_ids: db::ExternalIds {
                        imdb: db::NonEmptyString::try_new(format!(
                            "tt-movie-{}",
                            Uuid::new_v4()
                        ))
                        .ok(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
            set_state(ctx, user_id, movie.id, 0, 1_000_000_000).await;
        }
        // A user with nothing played gets nothing.
        user(ctx, "idle").await;

        let targets = gather_targets(ctx)
            .await
            .unwrap();
        assert_eq!(targets.len(), 2 * N);
        assert!(
            targets
                .iter()
                .all(|(_, m)| m.title == "Episode 2"
                    || m.title
                        .starts_with("Movie"))
        );

        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        PrefetchStreamsTask
            .run(
                ctx.clone(),
                tasks.clone(),
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();
        assert_eq!(
            addon
                .calls
                .load(SeqCst),
            2 * N
        );

        PrefetchStreamsTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();
        assert_eq!(
            addon
                .calls
                .load(SeqCst),
            2 * N,
            "fresh items are skipped"
        );
    }

    #[tokio::test]
    async fn run_is_capped() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        counting_addon(ctx).await;
        for i in 0..RUN_CAP {
            let user_id = user(ctx, &format!("c{i}")).await;
            for _ in 0..2 {
                let eps = series(ctx, 2).await;
                set_state(ctx, user_id, eps[0].id, 1, 0).await;
            }
        }
        assert_eq!(
            gather_targets(ctx)
                .await
                .unwrap()
                .len(),
            RUN_CAP
        );
    }

    #[tokio::test]
    async fn finishing_an_episode_prefetches_the_next_when_enabled() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let addon = counting_addon(ctx).await;
        let user_id = user(ctx, "viewer").await;
        let eps = series(ctx, 3).await;
        let sub = NextEpisodePrefetchSubscriber { ctx: ctx.clone() };
        let stop = |media_id, played| {
            Event::PlaybackStopped(crate::signals::PlaybackContext {
                user_id,
                media_id,
                played,
                ..Default::default()
            })
        };

        // Off by default.
        sub.handle(stop(eps[0].id, true))
            .await
            .unwrap();
        assert_eq!(
            addon
                .calls
                .load(SeqCst),
            0
        );

        let mut cfg = db::Settings::get_config_or_default(&ctx.db).await;
        cfg.prefetch_next_episode_streams = Some(true);
        db::Settings::set_config(&ctx.db, &cfg)
            .await
            .unwrap();

        // Stopped partway: the client resumes the same item, nothing to do.
        sub.handle(stop(eps[0].id, false))
            .await
            .unwrap();
        assert_eq!(
            addon
                .calls
                .load(SeqCst),
            0
        );

        sub.handle(stop(eps[0].id, true))
            .await
            .unwrap();
        assert_eq!(
            addon
                .calls
                .load(SeqCst),
            1
        );
        assert_eq!(
            next_episode(ctx, &eps[0])
                .await
                .unwrap()
                .map(|m| m.id),
            Some(eps[1].id)
        );
        // The last episode has no next one.
        sub.handle(stop(eps[2].id, true))
            .await
            .unwrap();
        assert_eq!(
            addon
                .calls
                .load(SeqCst),
            1
        );
    }
}
