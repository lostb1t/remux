use anyhow::Result;
use async_trait::async_trait;
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tracing::info;

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::{AppContext, db};

pub struct ClearCacheTask;

#[async_trait]
impl Task for ClearCacheTask {
    fn key(&self) -> &str {
        "ClearCache"
    }
    fn name(&self) -> &str {
        "Clear Cache"
    }
    fn description(&self) -> &str {
        "Clears the in-memory metadata store, the HTTP response cache and the stream lists, and deletes all cached images and extracted subtitles and fonts."
    }
    fn short_description(&self) -> &str {
        "Clears all caches"
    }
    fn category(&self) -> TaskCategory {
        TaskCategory::Maintenance
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<LibraryChange> {
        ctx.store
            .clear();
        crate::sdks::clear_http_cache();
        crate::addons::tmdb::clear_seasons();
        // Stream lists too: with a long stream TTL (`stream_ttl_secs`), clearing
        // the cache should still make the next request fetch fresh streams.
        db::Media::forget_all_stream_fetches();
        progress.set(50.0);
        // Everything but a `.tmp` an extraction is still writing.
        let dirs = super::clean_cache_directory::disk_cache_dirs(
            &ctx.config
                .data_dir,
        );
        let (removed, bytes) = tokio::task::spawn_blocking(move || {
            dirs.iter()
                .map(|dir| {
                    super::clean_cache_directory::clean_old_files(
                        dir,
                        SystemTime::now(),
                        Duration::ZERO,
                        super::clean_cache_directory::MAX_TMP_AGE,
                    )
                })
                .fold((0, 0), |(n, b), (dn, db)| (n + dn, b + db))
        })
        .await?;
        info!(removed, bytes, "cleared disk caches");
        progress.set(100.0);
        Ok(LibraryChange::Changed)
    }
}
