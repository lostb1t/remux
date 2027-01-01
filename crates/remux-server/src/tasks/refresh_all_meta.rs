use anyhow::Result;
use async_trait::async_trait;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tracing::{info, trace};

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::{AppContext, db};

pub struct RefreshAllMetaTask;

#[async_trait]
impl Task for RefreshAllMetaTask {
    fn key(&self) -> &str {
        "RefreshAllMeta"
    }
    fn name(&self) -> &str {
        "Refresh All Metadata"
    }
    fn description(&self) -> &str {
        "Fetches metadata (artwork, ratings, etc.) for all library items."
    }
    fn short_description(&self) -> &str {
        "Re-fetches metadata for every title, slow"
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
        const CHUNK_SIZE: u32 = 100;

        let task_started = std::time::Instant::now();
        let count_started = std::time::Instant::now();
        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media WHERE kind IN (?, ?, ?, ?)")
                .bind(db::MediaKind::Movie)
                .bind(db::MediaKind::Series)
                .bind(db::MediaKind::Artist)
                .bind(db::MediaKind::Album)
                .fetch_one(&ctx.db)
                .await?;
        let total = total as usize;
        trace!(
            target: "remux_server::metadata_refresh",
            total,
            elapsed = ?count_started.elapsed(),
            chunk_size = CHUNK_SIZE,
            "starting full metadata refresh"
        );

        // Shared counter incremented per item inside process_meta_batch so progress
        // updates as each concurrent item finishes, not once per full 100-item batch.
        let processed = Arc::new(AtomicUsize::new(0));
        let on_item_done: Arc<dyn Fn() + Send + Sync> = {
            let processed = Arc::clone(&processed);
            let progress = progress.clone();
            let total = total.max(1);
            Arc::new(move || {
                let n = processed.fetch_add(1, Ordering::Relaxed) + 1;
                progress.report(n, total);
            })
        };

        // A language selected mid-run only reaches the items after the
        // cursor, so a run that ends with more languages than it started
        // with goes round again.
        let mut languages = active_metadata_languages(&ctx).await?;

        // Cursor-based pagination: WHERE id > last_id guarantees forward progress even
        // when refresh fails and refreshed_at is not updated for an item.
        let mut last_id: Option<uuid::Uuid> = None;
        let mut batches = 0usize;
        loop {
            let fetch_started = std::time::Instant::now();
            let batch = if let Some(cursor) = last_id {
                sqlx::query_as::<_, db::Media>(
                    "SELECT * FROM media WHERE kind IN (?, ?, ?, ?) AND id > ? ORDER BY id LIMIT ?",
                )
                .bind(db::MediaKind::Movie)
                .bind(db::MediaKind::Series)
                .bind(db::MediaKind::Artist)
                .bind(db::MediaKind::Album)
                .bind(cursor)
                .bind(CHUNK_SIZE)
                .fetch_all(&ctx.db)
                .await?
            } else {
                sqlx::query_as::<_, db::Media>(
                    "SELECT * FROM media WHERE kind IN (?, ?, ?, ?) ORDER BY id LIMIT ?",
                )
                .bind(db::MediaKind::Movie)
                .bind(db::MediaKind::Series)
                .bind(db::MediaKind::Artist)
                .bind(db::MediaKind::Album)
                .bind(CHUNK_SIZE)
                .fetch_all(&ctx.db)
                .await?
            };

            if batch.is_empty() {
                let now = active_metadata_languages(&ctx).await?;
                let added: Vec<_> = now
                    .difference(&languages)
                    .collect();
                if added.is_empty() {
                    break;
                }
                info!(languages = ?added, "metadata language selected during the refresh, refreshing again");
                languages = now;
                last_id = None;
                processed.store(0, Ordering::Relaxed);
                continue;
            }
            batches += 1;
            let batch_len = batch.len();
            let fetch_elapsed = fetch_started.elapsed();
            trace!(
                target: "remux_server::metadata_refresh",
                batch = batches,
                items = batch_len,
                processed = processed.load(Ordering::Relaxed),
                fetch_elapsed = ?fetch_elapsed,
                "full metadata refresh batch starting"
            );
            last_id = batch
                .last()
                .map(|m| m.id);
            let batch_ids: Vec<uuid::Uuid> = batch
                .iter()
                .map(|m| m.id)
                .collect();
            let process_started = std::time::Instant::now();
            let id_map = ctx
                .addons
                .process_meta_batch(batch, &ctx, true, Some(Arc::clone(&on_item_done)))
                .await?;
            let rotated_ids: Vec<uuid::Uuid> = batch_ids
                .into_iter()
                .map(|id| {
                    id_map
                        .get(&id)
                        .copied()
                        .unwrap_or(id)
                })
                .collect();
            db::MediaImage::rotate_remote_ids(&ctx.db, &rotated_ids).await?;
            trace!(
                target: "remux_server::metadata_refresh",
                batch = batches,
                items = batch_len,
                processed = processed.load(Ordering::Relaxed),
                fetch_elapsed = ?fetch_elapsed,
                process_elapsed = ?process_started.elapsed(),
                "full metadata refresh batch complete"
            );
        }
        trace!(
            target: "remux_server::metadata_refresh",
            total,
            processed = processed.load(Ordering::Relaxed),
            batches,
            elapsed = ?task_started.elapsed(),
            "full metadata refresh complete"
        );

        // Drop provider translations in languages no user reads.
        let keep = active_metadata_languages(&ctx).await?;
        let pruned = db::MediaTranslation::prune_provider_rows(&ctx.db, &keep).await?;
        if pruned > 0 {
            info!(pruned, "removed translations in languages no user reads");
        }
        Ok(LibraryChange::Changed)
    }
}

async fn active_metadata_languages(
    ctx: &AppContext,
) -> Result<std::collections::BTreeSet<remux_sdks::remux::MetadataLanguage>> {
    let server_config = db::Settings::get_config_or_default(&ctx.db).await;
    Ok(db::active_metadata_languages(
        &ctx.db,
        server_config
            .preferred_metadata_language
            .as_deref(),
    )
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integration_test::{new_test_server, seed_movie};

    #[tokio::test]
    async fn refresh_all_meta_rotates_remote_image_ids_only() {
        let (_server, guard) = new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let movie = seed_movie(ctx).await;

        db::MediaImage::sync_from_media(
            &ctx.db,
            movie.id,
            &db::MediaImages {
                primary: vec![db::MediaImage {
                    id: uuid::Uuid::new_v4(),
                    media_id: uuid::Uuid::nil(),
                    image_type: db::ImageKind::Primary.to_string(),
                    image_index: 0,
                    path: "https://tmdb.org/poster.jpg".into(),
                    width: None,
                    height: None,
                    ..Default::default()
                }],
                backdrop: vec![db::MediaImage {
                    id: uuid::Uuid::new_v4(),
                    media_id: uuid::Uuid::nil(),
                    image_type: db::ImageKind::Backdrop.to_string(),
                    image_index: 0,
                    path: "/data/images/local-backdrop.jpg".into(),
                    width: None,
                    height: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let before = db::MediaImage::get_for_media(&ctx.db, &movie.id)
            .await
            .unwrap();
        let primary_before = before
            .get(db::ImageKind::Primary)
            .unwrap()
            .id;
        let backdrop_before = before
            .get(db::ImageKind::Backdrop)
            .unwrap()
            .id;

        RefreshAllMetaTask
            .run(
                ctx.clone(),
                std::sync::Arc::new(
                    crate::tasks::TaskService::new(ctx.clone())
                        .await
                        .unwrap(),
                ),
                crate::common::ProgressReporter::new(std::sync::Arc::new(
                    std::sync::atomic::AtomicU64::new(0),
                )),
            )
            .await
            .unwrap();

        let after = db::MediaImage::get_for_media(&ctx.db, &movie.id)
            .await
            .unwrap();
        let primary_after = after
            .get(db::ImageKind::Primary)
            .unwrap();
        let backdrop_after = after
            .get(db::ImageKind::Backdrop)
            .unwrap();

        assert!(
            primary_after
                .path
                .starts_with("https://"),
            "expected remote primary image URL, got {}",
            primary_after.path
        );
        assert_ne!(
            primary_after.id, primary_before,
            "remote image tag must rotate on RefreshAllMetaTask"
        );
        assert_eq!(backdrop_after.path, "/data/images/local-backdrop.jpg");
        assert_eq!(
            backdrop_after.id, backdrop_before,
            "local image tag must remain unchanged"
        );
    }
}
