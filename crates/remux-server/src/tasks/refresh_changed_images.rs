use anyhow::Result;
use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tracing::{debug, info};

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::{AppContext, api::images::fetch_changed, db};

const AT_ONCE: usize = 8;
/// A provider that failed this often in a row is left alone until the next run.
const FAILURES_MAX: usize = 5;

/// Gives a web picture that its provider has redrawn a new image id, since some
/// clients keep a picture for as long as its id stays the same.
pub struct RefreshChangedImagesTask;

#[async_trait]
impl Task for RefreshChangedImagesTask {
    fn key(&self) -> &str {
        "RefreshChangedImages"
    }
    fn name(&self) -> &str {
        "Refresh Changed Images"
    }
    fn description(&self) -> &str {
        "Asks providers whether the images clients have loaded were changed, once the time the provider gave for them is over, so that clients load the new ones."
    }
    fn short_description(&self) -> &str {
        "Finds images their provider has changed"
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
        let due = db::MediaImage::due_for_check(&ctx.db).await?;
        let total = due.len();
        let (done, changed) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let failures: Mutex<HashMap<String, usize>> = Mutex::default();
        stream::iter(due)
            .for_each_concurrent(AT_ONCE, |image| {
                let (ctx, progress) = (&ctx, &progress);
                let (done, changed, failures) = (&done, &changed, &failures);
                async move {
                    let host = url::Url::parse(&image.path)
                        .ok()
                        .and_then(|url| {
                            url.host_str()
                                .map(str::to_owned)
                        })
                        .unwrap_or_default();
                    let failed = failures
                        .lock()
                        .unwrap()
                        .get(&host)
                        .copied()
                        .unwrap_or(0);
                    if failed < FAILURES_MAX {
                        match check(&ctx.db, &image).await {
                            Ok(new) => {
                                changed.fetch_add(new.into(), Ordering::Relaxed);
                                failures
                                    .lock()
                                    .unwrap()
                                    .remove(&host);
                            }
                            Err(e) => {
                                debug!(%host, error = %e, "image check failed");
                                *failures
                                    .lock()
                                    .unwrap()
                                    .entry(host)
                                    .or_default() += 1;
                            }
                        }
                    }
                    let done = done.fetch_add(1, Ordering::Relaxed) + 1;
                    progress.set((done as f64 / total as f64 * 100.0).min(99.0));
                }
            })
            .await;
        let changed = changed.into_inner();
        info!(checked = total, changed, "checked images for changes");
        progress.set(100.0);
        Ok((changed > 0).into())
    }
}

/// Whether the provider has changed the picture, which then has a new id.
async fn check(db: &sqlx::SqlitePool, image: &db::DueImage) -> Result<bool> {
    let Some(seen) = fetch_changed(
        &image.path,
        image
            .etag
            .as_deref(),
    )
    .await?
    else {
        db::MediaImage::check_later(db, image.id).await?;
        return Ok(false);
    };
    Ok(db::MediaImage::seen(db, image.id, &seen).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_test::{new_test_server, seed_movie};
    use axum::{
        http::{HeaderMap, StatusCode, header},
        response::IntoResponse,
    };
    use axum_test::TestServer;
    use uuid::Uuid;

    /// A provider with one picture, and what it answered.
    #[derive(Default)]
    struct Provider {
        picture: Mutex<Vec<u8>>,
        with_etag: bool,
        down: std::sync::atomic::AtomicBool,
        sent: AtomicUsize,
        unchanged: AtomicUsize,
    }

    impl Provider {
        fn answer(&self, headers: &HeaderMap) -> axum::response::Response {
            if self
                .down
                .load(Ordering::SeqCst)
            {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            let picture = self
                .picture
                .lock()
                .unwrap()
                .clone();
            let etag = format!("\"{}\"", picture.len());
            if self.with_etag
                && headers
                    .get(header::IF_NONE_MATCH)
                    .is_some_and(|asked| asked == etag.as_str())
            {
                self.unchanged
                    .fetch_add(1, Ordering::SeqCst);
                return StatusCode::NOT_MODIFIED.into_response();
            }
            self.sent
                .fetch_add(1, Ordering::SeqCst);
            let mut resp =
                ([(header::CONTENT_TYPE, "image/jpeg")], picture).into_response();
            if self.with_etag {
                resp.headers_mut()
                    .insert(
                        header::ETAG,
                        etag.parse()
                            .unwrap(),
                    );
            }
            resp
        }

        fn redraw(&self, picture: &[u8]) {
            *self
                .picture
                .lock()
                .unwrap() = picture.to_vec();
        }

        fn counts(&self) -> (usize, usize) {
            (
                self.sent
                    .load(Ordering::SeqCst),
                self.unchanged
                    .load(Ordering::SeqCst),
            )
        }
    }

    struct Setup {
        server: TestServer,
        guard: crate::integration_test::TestGuard,
        provider: Arc<Provider>,
        movie: Uuid,
    }

    impl Setup {
        async fn new(with_etag: bool) -> Self {
            let provider = Arc::new(Provider {
                picture: Mutex::new(b"monday".to_vec()),
                with_etag,
                ..Default::default()
            });
            let app = axum::Router::new().route(
                "/poster.jpg",
                axum::routing::get({
                    let provider = provider.clone();
                    move |headers: HeaderMap| async move { provider.answer(&headers) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap();
            let url = format!(
                "http://{}/poster.jpg",
                listener
                    .local_addr()
                    .unwrap()
            );
            tokio::spawn(async move { axum::serve(listener, app).await });

            let (server, guard) = new_test_server()
                .await
                .unwrap();
            let movie = seed_movie(&guard.0)
                .await
                .id;
            db::MediaImage::save(
                &guard
                    .0
                    .db,
                movie,
                db::ImageKind::Primary,
                &url,
                None,
                None,
            )
            .await
            .unwrap();
            Self {
                server,
                guard,
                provider,
                movie,
            }
        }

        fn db(&self) -> &sqlx::SqlitePool {
            &self
                .guard
                .0
                .db
        }

        async fn image_id(&self) -> Uuid {
            db::MediaImage::get_for_media(self.db(), &self.movie)
                .await
                .unwrap()
                .get(db::ImageKind::Primary)
                .unwrap()
                .id
        }

        /// A client loads the poster, which is remembered shortly after.
        async fn load(&self) -> Vec<u8> {
            let resp = self
                .server
                .get(&format!("/items/{}/images/primary", self.movie))
                .await;
            resp.assert_status_ok();
            for _ in 0..200 {
                let seen: bool = sqlx::query_scalar(
                    "SELECT content IS NOT NULL FROM media_images WHERE media_id = ?",
                )
                .bind(self.movie)
                .fetch_one(self.db())
                .await
                .unwrap();
                if seen {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            resp.into_bytes()
                .to_vec()
        }

        async fn a_day_passes(&self) {
            sqlx::query(
                "UPDATE media_images SET check_after = '2000-01-01 00:00:00' \
                 WHERE check_after IS NOT NULL",
            )
            .execute(self.db())
            .await
            .unwrap();
        }

        async fn run(&self) -> LibraryChange {
            let ctx = &self
                .guard
                .0;
            RefreshChangedImagesTask
                .run(
                    ctx.clone(),
                    Arc::new(
                        TaskService::new(ctx.clone())
                            .await
                            .unwrap(),
                    ),
                    ProgressReporter::new(Arc::new(std::sync::atomic::AtomicU64::new(
                        0,
                    ))),
                )
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn a_redrawn_picture_gets_a_new_id_and_an_unchanged_one_keeps_it() {
        for with_etag in [true, false] {
            let t = Setup::new(with_etag).await;
            let monday = t
                .image_id()
                .await;

            // Nobody loaded it yet, so there is nothing to renew.
            assert_eq!(
                t.run()
                    .await,
                LibraryChange::Unchanged
            );
            assert_eq!(
                t.provider
                    .counts(),
                (0, 0)
            );

            assert_eq!(
                t.load()
                    .await,
                b"monday"
            );
            // Not asked again the same day.
            assert_eq!(
                t.run()
                    .await,
                LibraryChange::Unchanged
            );
            assert_eq!(
                t.provider
                    .counts(),
                (1, 0)
            );

            t.a_day_passes()
                .await;
            assert_eq!(
                t.run()
                    .await,
                LibraryChange::Unchanged
            );
            assert_eq!(
                t.image_id()
                    .await,
                monday
            );
            let asked = if with_etag { (1, 1) } else { (2, 0) };
            assert_eq!(
                t.provider
                    .counts(),
                asked
            );

            t.provider
                .redraw(b"tuesday");
            t.a_day_passes()
                .await;
            assert_eq!(
                t.run()
                    .await,
                LibraryChange::Changed
            );
            let tuesday = t
                .image_id()
                .await;
            assert_ne!(tuesday, monday);
            assert_eq!(
                t.load()
                    .await,
                b"tuesday"
            );
            t.a_day_passes()
                .await;
            assert_eq!(
                t.run()
                    .await,
                LibraryChange::Unchanged
            );
            assert_eq!(
                t.image_id()
                    .await,
                tuesday
            );
        }
    }

    #[tokio::test]
    async fn a_picture_that_is_never_the_same_keeps_its_id_for_the_day() {
        let t = Setup::new(false).await;
        t.load()
            .await;
        let id = t
            .image_id()
            .await;
        for picture in [b"one", b"two"] {
            t.provider
                .redraw(picture);
            assert_eq!(
                t.load()
                    .await,
                picture
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert_eq!(
                t.image_id()
                    .await,
                id
            );
        }
    }

    #[tokio::test]
    async fn a_provider_that_is_down_changes_nothing() {
        let t = Setup::new(true).await;
        t.load()
            .await;
        let id = t
            .image_id()
            .await;
        t.a_day_passes()
            .await;
        t.provider
            .down
            .store(true, Ordering::SeqCst);
        assert_eq!(
            t.run()
                .await,
            LibraryChange::Unchanged
        );
        assert_eq!(
            t.image_id()
                .await,
            id
        );
        // And it is asked again the next time.
        assert_eq!(
            db::MediaImage::due_for_check(t.db())
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn dead_addresses_do_not_keep_a_provider_from_being_asked() {
        let t = Setup::new(true).await;
        t.load()
            .await;
        let id = t
            .image_id()
            .await;
        let url: String = sqlx::query_scalar("SELECT path FROM media_images")
            .fetch_one(t.db())
            .await
            .unwrap();
        for n in 0..30 {
            sqlx::query(
                "INSERT INTO media_images (id, media_id, image_type, image_index, path, \
                   content, check_after) \
                 VALUES (?, ?, 'Backdrop', ?, ?, 'x', '1999-01-01 00:00:00')",
            )
            .bind(Uuid::new_v4())
            .bind(t.movie)
            .bind(n)
            .bind(url.replace("poster", &format!("gone{n}")))
            .execute(t.db())
            .await
            .unwrap();
        }
        t.provider
            .redraw(b"tuesday");
        t.a_day_passes()
            .await;
        sqlx::query(
            "UPDATE media_images SET check_after = '1999-01-01 00:00:00' \
             WHERE image_type = 'Backdrop'",
        )
        .execute(t.db())
        .await
        .unwrap();
        assert_eq!(
            t.run()
                .await,
            LibraryChange::Changed
        );
        assert_ne!(
            t.image_id()
                .await,
            id
        );
        // The dead ones are not asked for again the same day.
        assert!(
            db::MediaImage::due_for_check(t.db())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_picture_good_for_a_day_is_due_before_the_next_run() {
        let t = Setup::new(false).await;
        for (hours, latest) in [(0, 24), (24, 24), (48, 48)] {
            sqlx::query("UPDATE media_images SET check_after = NULL")
                .execute(t.db())
                .await
                .unwrap();
            let id = t
                .image_id()
                .await;
            let seen = db::SeenImage {
                content: Some("same".into()),
                etag: None,
                fresh_for: chrono::TimeDelta::hours(hours),
            };
            db::MediaImage::seen(t.db(), id, &seen)
                .await
                .unwrap();
            let due: chrono::NaiveDateTime =
                sqlx::query_scalar("SELECT check_after FROM media_images")
                    .fetch_one(t.db())
                    .await
                    .unwrap();
            let left = due - chrono::Utc::now().naive_utc();
            assert!(left < chrono::TimeDelta::hours(latest), "{hours}: {left}");
            assert!(
                left > chrono::TimeDelta::hours(latest - 5),
                "{hours}: {left}"
            );
        }
    }

    #[tokio::test]
    async fn another_address_is_not_a_changed_picture() {
        let t = Setup::new(true).await;
        t.load()
            .await;
        let images = db::MediaImages {
            primary: vec![db::MediaImage {
                id: Uuid::new_v4(),
                media_id: t.movie,
                image_type: db::ImageKind::Primary.to_string(),
                image_index: 0,
                path: "https://example.org/other.jpg".into(),
                width: None,
                height: None,
            }],
            ..Default::default()
        };
        db::MediaImage::sync_from_media(t.db(), t.movie, &images)
            .await
            .unwrap();
        t.a_day_passes()
            .await;
        assert!(
            db::MediaImage::due_for_check(t.db())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
