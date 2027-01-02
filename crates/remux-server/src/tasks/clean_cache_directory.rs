use anyhow::Result;
use async_trait::async_trait;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tracing::{info, warn};

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::AppContext;

/// Cached files older than this are deleted. Same age Jellyfin's "Clean
/// Cache Directory" task uses for its cache folder.
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A `.tmp` file is a half-written extraction; anything this old belongs to
/// a run that died (extractions time out after 10 minutes).
pub(super) const MAX_TMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The on-disk caches whose files are rebuilt on demand: resized images, and
/// extracted subtitles, PGS tracks and fonts. Not all of `cache/`: the
/// torrent client keeps its data there too.
pub(super) fn disk_cache_dirs(data_dir: &Path) -> [PathBuf; 2] {
    [
        data_dir
            .join("cache")
            .join("images"),
        data_dir.join("subtitle-cache"),
    ]
}

/// Jellyfin's "Clean Cache Directory" (same key), for remux's disk caches.
pub struct CleanCacheDirectoryTask;

#[async_trait]
impl Task for CleanCacheDirectoryTask {
    fn key(&self) -> &str {
        "DeleteCacheFiles"
    }
    fn name(&self) -> &str {
        "Clean Cache Directory"
    }
    fn description(&self) -> &str {
        "Deletes cached images and extracted subtitles and fonts that haven't been rewritten in 30 days, trickplay images of files not played for 30 days, images and downloaded subtitles of removed titles, stream lists older than a day, and activity log entries older than the retention setting. Cached files are created again on demand."
    }
    fn short_description(&self) -> &str {
        "Deletes cache files older than 30 days"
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
        let library = ctx
            .config
            .data_dir
            .join("meta")
            .join("library");
        let rows = super::orphan_images::sweep_orphan_image_rows(&ctx.db).await?;
        let folders = super::orphan_images::sweep_orphan_folders(
            &ctx.db,
            &library,
            super::orphan_images::GRACE,
        )
        .await?;
        info!(rows, folders, "swept orphaned images");
        let subtitles = super::orphan_images::sweep_orphan_folders(
            &ctx.db,
            &crate::downloaded_subtitles::root_dir(
                &ctx.config
                    .data_dir,
            ),
            super::orphan_images::GRACE,
        )
        .await?;
        info!(subtitles, "swept downloaded subtitles of removed titles");
        let dirs = disk_cache_dirs(
            &ctx.config
                .data_dir,
        );
        let (removed, bytes) = tokio::task::spawn_blocking(move || {
            dirs.iter()
                .map(|dir| {
                    clean_old_files(dir, SystemTime::now(), MAX_AGE, MAX_TMP_AGE)
                })
                .fold((0, 0), |(n, b), (dn, db)| (n + dn, b + db))
        })
        .await?;
        info!(removed, bytes, "cleaned cache directory");
        let previews = crate::services::seek_previews::root_dir(
            &ctx.config
                .data_dir,
        );
        let (sets, bytes) = tokio::task::spawn_blocking(move || {
            crate::services::seek_previews::clean_old_sets(
                &previews,
                SystemTime::now(),
                MAX_AGE,
            )
        })
        .await?;
        info!(sets, bytes, "cleaned seek previews");
        progress.set(50.0);
        let streams = prune_stale_streams(&ctx.db).await?;
        info!(streams, "pruned stale stream rows");
        progress.set(75.0);
        // The activity log is otherwise only trimmed when a device is deleted.
        crate::db::ActivityLog::rotate(
            &ctx.db,
            ctx.config
                .activity_log_retention_days,
        )
        .await?;
        progress.set(100.0);
        Ok(LibraryChange::Unchanged)
    }
}

/// Stream rows deleted per statement, so the sweep never holds the write lock
/// for long. It pauses between batches so waiting writers get their turn.
const STREAM_PRUNE_BATCH: i64 = 1_000;

/// Deletes stream rows older than a day, for every item. Refreshing an item's
/// streams already deletes its own (`AddonService::refresh_streams`), and a
/// row that old is past any stream TTL, so it is never served again; this
/// catches the items nobody opens again. Returns the rows deleted.
pub(super) async fn prune_stale_streams(db: &sqlx::SqlitePool) -> Result<u64> {
    let mut deleted = 0;
    loop {
        let done = sqlx::query(
            "DELETE FROM media WHERE id IN (
                SELECT id FROM media
                WHERE kind = 'stream' AND updated_at < datetime('now', '-1 days')
                LIMIT ?
            )",
        )
        .bind(STREAM_PRUNE_BATCH)
        .execute(db)
        .await?
        .rows_affected();
        deleted += done;
        if done < STREAM_PRUNE_BATCH as u64 {
            return Ok(deleted);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Deletes regular files in `dir` last written more than `max_age` before
/// `now` (`max_tmp_age` for `.tmp` leftovers). Returns (files, bytes) removed.
pub(super) fn clean_old_files(
    dir: &Path,
    now: SystemTime,
    max_age: Duration,
    max_tmp_age: Duration,
) -> (usize, u64) {
    let mut removed = 0usize;
    let mut bytes = 0u64;
    for entry in super::iter_dir(dir) {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let limit = if entry
            .path()
            .extension()
            .is_some_and(|e| e == "tmp")
        {
            max_tmp_age
        } else {
            max_age
        };
        let age = meta
            .modified()
            .ok()
            .and_then(|m| {
                now.duration_since(m)
                    .ok()
            });
        if age.is_none_or(|a| a <= limit) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => {
                removed += 1;
                bytes += meta.len();
            }
            Err(e) => warn!(
                "failed to remove cached file {}: {e}",
                entry
                    .path()
                    .display()
            ),
        }
    }
    (removed, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(dir: &Path, name: &str, age: Duration) {
        let path = dir.join(name);
        std::fs::write(&path, b"x").unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap();
        file.set_modified(SystemTime::now() - age)
            .unwrap();
    }

    #[test]
    fn deletes_only_files_past_their_age() {
        let dir = tempfile::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        touch(dir.path(), "old.srt", 31 * day);
        touch(dir.path(), "fresh.ass", 2 * day);
        touch(dir.path(), "stale.ass.tmp", 2 * day);
        touch(dir.path(), "running.sup.tmp", Duration::from_secs(60));
        std::fs::create_dir(
            dir.path()
                .join("subdir"),
        )
        .unwrap();

        let (removed, bytes) =
            clean_old_files(dir.path(), SystemTime::now(), MAX_AGE, MAX_TMP_AGE);

        assert_eq!((removed, bytes), (2, 2));
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| {
                e.unwrap()
                    .file_name()
                    .into_string()
                    .unwrap()
            })
            .collect();
        left.sort();
        assert_eq!(left, ["fresh.ass", "running.sup.tmp", "subdir"]);
    }

    async fn save(
        db: &sqlx::SqlitePool,
        kind: crate::db::MediaKind,
        parent: Option<uuid::Uuid>,
    ) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        let mut m = crate::db::Media {
            id,
            title: "x".into(),
            kind,
            parent_id: parent,
            external_ids: crate::db::ExternalIds {
                imdb: crate::db::NonEmptyString::try_new(format!("tt{}", id.simple()))
                    .ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        m.save(db)
            .await
            .unwrap();
        m.id
    }

    async fn age(db: &sqlx::SqlitePool, id: uuid::Uuid, days: i64) {
        sqlx::query("UPDATE media SET updated_at = datetime('now', ?) WHERE id = ?")
            .bind(format!("-{days} days"))
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }

    // Refreshing an item deletes only its own stale stream rows, so the rows
    // of items nobody opens again used to stay forever.
    #[tokio::test]
    async fn cleaning_prunes_stale_streams_of_every_item() {
        use crate::db::MediaKind;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let movie = save(db, MediaKind::Movie, None).await;
        let stale = save(db, MediaKind::Stream, Some(movie)).await;
        let fresh = save(db, MediaKind::Stream, Some(movie)).await;
        let other = save(db, MediaKind::Movie, None).await;
        age(db, stale, 2).await;
        age(db, movie, 2).await;
        age(db, other, 30).await;

        let ctx = &guard.0;
        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        CleanCacheDirectoryTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();

        let left: Vec<uuid::Uuid> =
            sqlx::query_scalar("SELECT id FROM media WHERE id IN (?, ?, ?, ?)")
                .bind(movie)
                .bind(stale)
                .bind(fresh)
                .bind(other)
                .fetch_all(db)
                .await
                .unwrap();
        assert_eq!(left.len(), 3);
        assert!(!left.contains(&stale));
    }

    // The activity log has a retention setting, but it was only applied when a
    // device was deleted, so the log of a server that never deletes one grew
    // without bound.
    #[tokio::test]
    async fn cleaning_applies_the_activity_log_retention() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let db = &ctx.db;
        let uid = uuid::Uuid::new_v4();
        let retention = ctx
            .config
            .activity_log_retention_days;
        for action in ["old", "recent"] {
            crate::db::ActivityLog::insert(
                db, &uid, "u", action, None, None, None, None, None, None,
            )
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE activity_log SET timestamp = datetime('now', ?) WHERE action = 'old'",
        )
        .bind(format!("-{} days", retention + 1))
        .execute(db)
        .await
        .unwrap();

        let tasks = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        CleanCacheDirectoryTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();

        let left: Vec<String> =
            sqlx::query_scalar("SELECT action FROM activity_log WHERE user_id = ?")
                .bind(uid.to_string())
                .fetch_all(db)
                .await
                .unwrap();
        assert_eq!(left, ["recent"]);
    }

    #[tokio::test]
    async fn prunes_stale_streams_in_batches() {
        use crate::db::MediaKind;
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let movie = save(db, MediaKind::Movie, None).await;
        let rows: Vec<crate::db::Media> = (0..STREAM_PRUNE_BATCH + 3)
            .map(|_| crate::db::Media {
                id: uuid::Uuid::new_v4(),
                title: "x".into(),
                kind: MediaKind::Stream,
                parent_id: Some(movie),
                ..Default::default()
            })
            .collect();
        crate::db::Media::upsert(db, &rows)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET updated_at = datetime('now', '-2 days') WHERE kind = 'stream'")
            .execute(db)
            .await
            .unwrap();

        assert_eq!(
            prune_stale_streams(db)
                .await
                .unwrap(),
            STREAM_PRUNE_BATCH as u64 + 3
        );
    }

    #[test]
    fn the_torrent_cache_is_not_a_disk_cache() {
        // The torrent client keeps its data in `cache/` itself; an age-based
        // clean there could delete data a playing torrent still needs.
        let data_dir = Path::new("/data");
        let dirs = disk_cache_dirs(data_dir);
        assert!(
            dirs.iter()
                .all(|d| d != &data_dir.join("cache"))
        );
        assert!(
            dirs.iter()
                .all(|d| d.starts_with(data_dir))
        );
    }

    #[test]
    fn missing_directory_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (removed, _) = clean_old_files(
            &dir.path()
                .join("nope"),
            SystemTime::now(),
            MAX_AGE,
            MAX_TMP_AGE,
        );
        assert_eq!(removed, 0);
    }
}
