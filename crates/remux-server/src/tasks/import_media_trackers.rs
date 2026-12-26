use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::{AppContext, db, services::media_tracker};

pub struct ImportMediaTrackersTask;

#[async_trait]
impl Task for ImportMediaTrackersTask {
    fn key(&self) -> &str {
        "ImportMediaTrackers"
    }

    fn name(&self) -> &str {
        "Import Tracker History"
    }

    fn description(&self) -> &str {
        "Imports watch history and playback progress from every user's connected tracking services. Only adds state: nothing is ever unmarked."
    }

    fn short_description(&self) -> &str {
        "Imports history from connected trackers"
    }

    fn category(&self) -> TaskCategory {
        TaskCategory::Users
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<LibraryChange> {
        if !ctx
            .addons
            .has_media_tracker()
        {
            progress.set(100.0);
            return Ok(LibraryChange::Unchanged);
        }
        let trackers = db::UserMediaTracker::list_connected(&ctx.db).await?;
        let skipped = db::UserMediaTracker::count_not_connected(&ctx.db).await?;
        if let Some(note) = skipped_note(trackers.len(), &skipped) {
            warn!("{note}");
        }
        let total = trackers.len();
        let mut failed = 0_usize;
        for (idx, tracker) in trackers
            .iter()
            .enumerate()
        {
            // One user's failure is recorded on their connection and must not
            // keep the others from importing.
            match media_tracker::import_history(&ctx, tracker).await {
                Ok(summary) => info!(
                    user = %tracker.user_id,
                    addon = %tracker.addon_id,
                    unchanged = summary.unchanged,
                    marked_played = summary.marked_played,
                    positions_restored = summary.positions_restored,
                    marked_unplayed = summary.marked_unplayed,
                    unmatched = summary.unmatched,
                    "imported tracker history"
                ),
                Err(e) => {
                    failed += 1;
                    warn!(
                        user = %tracker.user_id,
                        addon = %tracker.addon_id,
                        error = %e,
                        "tracker history import failed"
                    );
                }
            }
            progress.set((idx + 1) as f64 * 100.0 / total as f64);
        }
        info!(total, failed, "tracker history import finished");
        progress.set(100.0);
        Ok(LibraryChange::Changed)
    }
}

/// Why an import imports less than an admin may expect. `None` when every
/// connection is being imported.
fn skipped_note(
    connected: usize,
    skipped: &[(db::MediaTrackerStatus, i64)],
) -> Option<String> {
    let skipped: Vec<String> = skipped
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(status, n)| format!("{n} {status}"))
        .collect();
    match (connected, skipped.is_empty()) {
        (_, false) => Some(format!(
            "tracker connections skipped until they are reconnected: {}",
            skipped.join(", ")
        )),
        (0, true) => Some(
            "no user has connected a tracker account yet: enabling the add-on is \
             not enough, each user's own account has to be connected (Tracking, \
             on the user's page in the dashboard)"
                .to_string(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        addons::{media_tracker::MediaTrackerCredentials, trakt::TraktAddon},
        db::{MediaTrackerStatus, UserMediaTracker},
        integration_test::{new_test_server, register_media_tracker, seed_movie},
    };
    use httpmock::{Method::GET, MockServer};
    use serde_json::json;
    use std::sync::atomic::AtomicU64;

    fn watched_heat(server: &MockServer) -> httpmock::Mock<'_> {
        let movies = server.mock(|when, then| {
            when.method(GET)
                .path("/sync/watched/movies")
                .query_param("page", "1");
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
        for path in ["/sync/watched/shows", "/sync/playback"] {
            server.mock(|when, then| {
                when.method(GET)
                    .path(path);
                then.status(200)
                    .json_body(json!([]));
            });
        }
        server.mock(|when, then| {
            when.method(GET)
                .path("/sync/last_activities");
            then.status(200)
                .json_body(
                    json!({ "movies": { "watched_at": "2024-01-01T10:00:00.000Z" } }),
                );
        });
        movies
    }

    async fn connect(
        ctx: &AppContext,
        server: &MockServer,
        user: &db::User,
        status: MediaTrackerStatus,
    ) {
        let addon = TraktAddon::new(
            "cid".into(),
            Some("secret".into()),
            &server.base_url(),
            &server.base_url(),
            remux_sdks::SharedRateLimit::new(),
        )
        .unwrap();
        let row = register_media_tracker(ctx, "Trakt", Arc::new(addon)).await;
        let creds = MediaTrackerCredentials::new(json!({
            "access_token": "at", "refresh_token": "rt", "expires_at": 4_102_444_800_i64
        }));
        let mut tracker = UserMediaTracker::new(user.id, row.id, creds, vec![]);
        tracker.status = status;
        tracker
            .upsert(&ctx.db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn imports_every_connected_tracker_and_skips_expired_ones() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = seed_movie(ctx).await;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let live = MockServer::start();
        let live_movies = watched_heat(&live);
        connect(ctx, &live, &user, MediaTrackerStatus::Connected).await;
        let expired = MockServer::start();
        let expired_movies = watched_heat(&expired);
        connect(ctx, &expired, &user, MediaTrackerStatus::AuthExpired).await;

        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        ImportMediaTrackersTask
            .run(
                ctx.clone(),
                tasks.clone(),
                ProgressReporter::new(Arc::new(AtomicU64::new(0))),
            )
            .await
            .unwrap();

        assert_eq!(live_movies.hits(), 1);
        assert_eq!(expired_movies.hits(), 0);
        let state = db::UserMediaState::get_or_new(&ctx.db, &user, &movie)
            .await
            .unwrap();
        assert_eq!(state.play_count, 1);

        // Nothing changed on Trakt: the next run reads only its activity.
        ImportMediaTrackersTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Arc::new(AtomicU64::new(0))),
            )
            .await
            .unwrap();
        assert_eq!(live_movies.hits(), 1);
    }

    #[test]
    fn an_import_with_nothing_to_do_says_why() {
        use db::MediaTrackerStatus::{AuthExpired, Error};
        assert!(
            skipped_note(0, &[])
                .unwrap()
                .contains("no user has connected")
        );
        assert_eq!(
            skipped_note(1, &[(AuthExpired, 2), (Error, 1)]).as_deref(),
            Some(
                "tracker connections skipped until they are reconnected: \
                 2 auth_expired, 1 error"
            )
        );
        assert_eq!(skipped_note(3, &[]), None);
    }

    #[tokio::test]
    async fn skipped_connections_are_counted_by_status() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let user = db::User::get_by_username(&ctx.db, "test")
            .await
            .unwrap()
            .unwrap();
        let server = MockServer::start();
        connect(ctx, &server, &user, MediaTrackerStatus::Connected).await;
        connect(ctx, &server, &user, MediaTrackerStatus::AuthExpired).await;

        let skipped = UserMediaTracker::count_not_connected(&ctx.db)
            .await
            .unwrap();

        assert_eq!(skipped, vec![(MediaTrackerStatus::AuthExpired, 1)]);
    }

    #[tokio::test]
    async fn the_task_is_registered_with_a_default_schedule() {
        let (_s, guard) = new_test_server()
            .await
            .unwrap();
        let service = TaskService::new(
            guard
                .0
                .clone(),
        )
        .await
        .unwrap();
        let handlers = service
            .get_task_handlers()
            .await;
        let view = handlers
            .get("importmediatrackers")
            .expect("task is registered");
        assert_eq!(
            view.task
                .category(),
            TaskCategory::Users
        );
        let triggers = db::TaskTrigger::get_all(
            &guard
                .0
                .db,
        )
        .await
        .unwrap();
        assert!(
            triggers
                .iter()
                .any(|t| t.task_id == "ImportMediaTrackers"
                    && t.cron
                        .is_some())
        );
    }
}
