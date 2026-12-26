use anyhow::Result;
use std::{
    path::Path,
    time::{Duration, SystemTime},
};
use tracing::warn;
use uuid::Uuid;

use crate::db::media::SQLITE_VAR_LIMIT;

/// Rows and folders handled per step, so the sweep never holds the write lock
/// for long. It pauses between steps so waiting writers get their turn.
const BATCH: usize = 500;
/// At most this many folders are removed per run; a bigger backlog is worked
/// off over the following runs.
const MAX_FOLDERS_PER_RUN: usize = 5_000;
/// Rows and folders younger than this are left alone: an item's images are
/// written around the time its row is, and the two are not one transaction.
pub(super) const GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// An id is in use when it is a `media` row or the owner (left side) of a
/// relation: catalogs and collections can exist only as relation owners, and
/// their generated covers live in an image folder of that id.
///
/// Deletes `media_images` rows whose item no longer exists. The foreign key
/// cascades normally; rows survive bulk purges, which run with foreign keys
/// off. Walks the primary key once, so the cost is one pass however many
/// rows are orphaned. Returns the rows deleted.
pub(super) async fn sweep_orphan_image_rows(db: &sqlx::SqlitePool) -> Result<u64> {
    let mut deleted = 0;
    let mut after = Uuid::nil();
    loop {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT i.id FROM media_images i
             WHERE i.id > ?1
               AND i.created_at < datetime('now', '-1 days')
               AND NOT EXISTS (SELECT 1 FROM media m WHERE m.id = i.media_id)
               AND NOT EXISTS (SELECT 1 FROM media_relations r WHERE r.left_media_id = i.media_id)
             ORDER BY i.id LIMIT ?2",
        )
        .bind(after)
        .bind(BATCH as i64)
        .fetch_all(db)
        .await?;
        let Some(last) = ids.last() else {
            return Ok(deleted);
        };
        after = *last;
        let mut qb = sqlx::QueryBuilder::new("DELETE FROM media_images WHERE id IN (");
        let mut sep = qb.separated(", ");
        for id in &ids {
            sep.push_bind(id);
        }
        qb.push(")");
        deleted += qb
            .build()
            .execute(db)
            .await?
            .rows_affected();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Deletes the folders under `root` (images in `<data>/meta/library`, picked
/// subtitles in `<data>/downloaded-subtitles`) whose name is an item id that no
/// longer exists. Only real directories
/// named exactly like a hyphenated UUID and untouched for `grace` are
/// considered, and each chunk is checked against the database right before
/// it is removed. Returns the folders removed.
pub(super) async fn sweep_orphan_folders(
    db: &sqlx::SqlitePool,
    root: &Path,
    grace: Duration,
) -> Result<usize> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(0);
    };
    let cutoff = SystemTime::now()
        .checked_sub(grace)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut removed = 0;
    let mut chunk: Vec<(Uuid, std::path::PathBuf)> = Vec::with_capacity(BATCH);
    let mut entries = entries
        .flatten()
        .peekable();
    while entries
        .peek()
        .is_some()
        && removed < MAX_FOLDERS_PER_RUN
    {
        chunk.clear();
        for entry in entries
            .by_ref()
            .take(BATCH * 4)
        {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.is_dir()
                || !meta
                    .modified()
                    .is_ok_and(|m| m < cutoff)
            {
                continue;
            }
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|n| Uuid::try_parse(n).ok())
                .filter(|id| id.to_string() == name.to_string_lossy())
            else {
                continue;
            };
            chunk.push((id, entry.path()));
            if chunk.len() == BATCH {
                break;
            }
        }
        if chunk.is_empty() {
            continue;
        }
        let mut live = std::collections::HashSet::new();
        for part in chunk.chunks(SQLITE_VAR_LIMIT) {
            for sql in [
                "SELECT id FROM media WHERE id IN (",
                "SELECT DISTINCT left_media_id FROM media_relations WHERE left_media_id IN (",
            ] {
                let mut qb = sqlx::QueryBuilder::new(sql);
                let mut sep = qb.separated(", ");
                for (id, _) in part {
                    sep.push_bind(id);
                }
                qb.push(")");
                live.extend(
                    qb.build_query_scalar::<Uuid>()
                        .fetch_all(db)
                        .await?,
                );
            }
        }
        for (_, path) in chunk
            .iter()
            .filter(|(id, _)| !live.contains(id))
        {
            match std::fs::remove_dir_all(path) {
                Ok(()) => removed += 1,
                Err(e) => warn!("failed to remove {}: {e}", path.display()),
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::MediaKind;

    async fn movie(db: &sqlx::SqlitePool) -> Uuid {
        let id = Uuid::new_v4();
        let mut m = crate::db::Media {
            id,
            title: "x".into(),
            kind: MediaKind::Movie,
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
        id
    }

    async fn image_row(db: &mut sqlx::SqliteConnection, media_id: Uuid, age_days: i64) {
        sqlx::query(
            "INSERT INTO media_images (id, media_id, image_type, image_index, path, created_at)
             VALUES (?, ?, 'Primary', ?, 'p.jpg', datetime('now', ?))",
        )
        .bind(Uuid::new_v4())
        .bind(media_id)
        .bind(age_days)
        .bind(format!("-{age_days} days"))
        .execute(db)
        .await
        .unwrap();
    }

    fn folder(root: &Path, name: &str, age: Duration) -> std::path::PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("primary.jpg"), b"x").unwrap();
        std::fs::File::open(&dir)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
        dir
    }

    // Deleting an item left its image rows (bulk purges run with foreign keys
    // off) and its image folder behind.
    #[tokio::test]
    async fn sweeps_image_rows_of_missing_items() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let kept = movie(db).await;
        let gone = Uuid::new_v4();
        // Bulk purges run with foreign keys off, which is how rows get orphaned.
        let mut conn = db
            .acquire()
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .unwrap();
        image_row(&mut conn, kept, 5).await;
        image_row(&mut conn, gone, 5).await;
        let owner = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media_relations (relation_id, left_media_id, right_media_id) VALUES (?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(owner)
        .bind(kept)
        .execute(&mut *conn)
        .await
        .unwrap();
        image_row(&mut conn, owner, 5).await; // owner of relations only
        image_row(&mut conn, gone, 0).await; // young: may belong to an item being added
        drop(conn);

        // Production stores every id as a BLOB uuid; the sweep must read them so.
        let text_ids: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_images WHERE typeof(id) != 'blob' OR typeof(media_id) != 'blob'",
        )
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(text_ids, 0);

        assert_eq!(
            sweep_orphan_image_rows(db)
                .await
                .unwrap(),
            1
        );
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_images")
            .fetch_one(db)
            .await
            .unwrap();
        assert_eq!(left, 3);
    }

    #[tokio::test]
    async fn sweeps_only_old_image_folders_without_an_item() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let root = tempfile::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let alive = movie(db).await;
        let kept = folder(root.path(), &alive.to_string(), 30 * day);
        let gone = folder(root.path(), &Uuid::new_v4().to_string(), 30 * day);
        // A catalog or collection that is only the owner of relations.
        let owner = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media_relations (relation_id, left_media_id, right_media_id) VALUES (?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(owner)
        .bind(alive)
        .execute(db)
        .await
        .unwrap();
        let catalog = folder(root.path(), &owner.to_string(), 30 * day);
        let young = folder(root.path(), &Uuid::new_v4().to_string(), Duration::ZERO);
        let named = folder(root.path(), "not-an-id", 30 * day);
        let simple = folder(
            root.path(),
            &Uuid::new_v4()
                .simple()
                .to_string(),
            30 * day,
        );
        let file = root
            .path()
            .join(Uuid::new_v4().to_string());
        std::fs::write(&file, b"x").unwrap();

        assert_eq!(
            sweep_orphan_folders(db, root.path(), GRACE)
                .await
                .unwrap(),
            1
        );
        assert!(!gone.exists());
        for p in [kept, catalog, young, named, simple, file] {
            assert!(p.exists(), "{p:?}");
        }
        assert_eq!(
            sweep_orphan_folders(
                db,
                &root
                    .path()
                    .join("nope"),
                GRACE
            )
            .await
            .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn the_daily_cache_task_runs_the_sweep() {
        use crate::tasks::{ProgressReporter, Task, TaskService};
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = &guard.0;
        let library = ctx
            .config
            .data_dir
            .join("meta")
            .join("library");
        let gone = folder(&library, &Uuid::new_v4().to_string(), 3 * GRACE);
        let subtitles = crate::downloaded_subtitles::root_dir(
            &ctx.config
                .data_dir,
        );
        let kept_subtitle = folder(
            &subtitles,
            &movie(&ctx.db)
                .await
                .to_string(),
            3 * GRACE,
        );
        let gone_subtitle = folder(&subtitles, &Uuid::new_v4().to_string(), 3 * GRACE);
        let tasks = std::sync::Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        crate::tasks::clean_cache_directory::CleanCacheDirectoryTask
            .run(
                ctx.clone(),
                tasks,
                ProgressReporter::new(Default::default()),
            )
            .await
            .unwrap();
        assert!(!gone.exists());
        assert!(!gone_subtitle.exists());
        assert!(kept_subtitle.exists());
    }
}
