//! Removes movies and series nobody uses, with their seasons, episodes and
//! links, then the people no title links to anymore.
//!
//! A title is kept when it or anything under it (seasons, episodes, streams)
//! has user data of any user (played, resume point, favourite, watchlist,
//! rating, ignored, track choices), is in a playlist, has a local or WebDAV
//! file, or was added or played within `unused_items_keep_days`. Catalog and
//! collection membership does not keep a title. Every other kind of
//! row is left alone. The image folders of deleted rows are removed after
//! each batch commits.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{Duration, NaiveDateTime, Utc};
use sqlx::{Connection, SqliteConnection};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{info, warn};
use uuid::Uuid;

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::{AppContext, db, services::image::ImageService};

/// Titles checked per read query in the first pass.
const SCAN_BATCH: usize = 500;
/// Titles (or people) deleted per write transaction, so other writers wait
/// for a short batch rather than for the whole run.
const DELETE_BATCH: usize = 100;
const DEFAULT_KEEP_DAYS: i64 = 30;

pub struct RemoveUnusedItemsTask;

#[async_trait]
impl Task for RemoveUnusedItemsTask {
    fn key(&self) -> &str {
        "RemoveUnusedItems"
    }

    fn name(&self) -> &str {
        "Remove Unused Items"
    }

    fn description(&self) -> &str {
        "Deletes movies and series, with their seasons and episodes, that have no user data, \
         are in no playlist, have no local file, and were not added or played recently; then \
         deletes people no title links to and nobody favourited."
    }

    fn short_description(&self) -> &str {
        "Deletes titles and people nobody uses"
    }

    fn category(&self) -> TaskCategory {
        TaskCategory::Maintenance
    }

    fn destructive(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<LibraryChange> {
        let cfg = db::Settings::get_config_or_default(&ctx.db).await;
        let keep_days = cfg
            .unused_items_keep_days
            .unwrap_or(DEFAULT_KEEP_DAYS)
            .max(0);
        let dry_run = cfg
            .unused_items_dry_run
            .unwrap_or(false);
        let cutoff = Utc::now().naive_utc() - Duration::days(keep_days);

        let mut conn = ctx
            .db
            .acquire()
            .await?;
        let result = remove_unused(
            &mut conn,
            &ctx.config
                .data_dir,
            cutoff,
            dry_run,
            &progress,
        )
        .await;
        drop_temp_tables(&mut conn).await;
        let removed = result?;
        progress.set(100.0);
        Ok(LibraryChange::from(removed > 0))
    }
}

/// Rows per kind in a set of title trees (titles, seasons, episodes, streams...).
#[derive(Debug, Default)]
struct Counts(BTreeMap<String, i64>);

impl Counts {
    fn add(&mut self, other: Counts) {
        for (kind, n) in other.0 {
            *self
                .0
                .entry(kind)
                .or_default() += n;
        }
    }

    fn get(&self, kind: &str) -> i64 {
        self.0
            .get(kind)
            .copied()
            .unwrap_or(0)
    }
}

/// Finds and (unless `dry_run`) deletes the unused titles, then the people
/// left without links. Returns how many `media` rows were deleted.
async fn remove_unused(
    conn: &mut SqliteConnection,
    data_dir: &Path,
    cutoff: NaiveDateTime,
    dry_run: bool,
    progress: &ProgressReporter,
) -> Result<u64> {
    create_temp_tables(conn, cutoff).await?;

    // Pass 1, read only: every unused title.
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media WHERE kind IN ('movie', 'series')",
    )
    .fetch_one(&mut *conn)
    .await?;
    let scan = progress.scaled(0.0, 40.0);
    let mut unused = Vec::new();
    let mut counts = Counts::default();
    let mut after: Option<Uuid> = None;
    let mut scanned = 0usize;
    loop {
        let ids = next_titles(conn, after).await?;
        let Some(last) = ids.last() else {
            break;
        };
        after = Some(*last);
        scanned += ids.len();
        let (found, found_counts) = unused_among(conn, &ids, cutoff).await?;
        unused.extend(found);
        counts.add(found_counts);
        scan.report(scanned, total.max(1) as usize);
    }
    let people = orphan_people(conn, cutoff, None).await?;
    info!(
        movies = counts.get("movie"),
        series = counts.get("series"),
        seasons = counts.get("season"),
        episodes = counts.get("episode"),
        streams = counts.get("stream"),
        unlinked_people = people.len(),
        keep_days = (Utc::now().naive_utc() - cutoff).num_days(),
        dry_run,
        "unused items found"
    );
    if dry_run {
        return Ok(0);
    }

    // Pass 2: delete in short write transactions, checking each batch again
    // inside its transaction (a title may have been played since pass 1).
    let delete = progress.scaled(40.0, 90.0);
    let mut deleted = 0u64;
    let mut deleted_titles = 0usize;
    let mut image_dirs = 0usize;
    for (i, chunk) in unused
        .chunks(DELETE_BATCH)
        .enumerate()
    {
        let mut tx = conn
            .begin_with("BEGIN IMMEDIATE")
            .await?;
        let (still_unused, _) = unused_among(&mut tx, chunk, cutoff).await?;
        // Every row of the trees about to go, for their image folders.
        let rows = sqlx::query_scalar::<_, Uuid>("SELECT id FROM _unused_tree")
            .fetch_all(&mut *tx)
            .await?;
        deleted_titles += still_unused.len();
        // The whole tree goes by id (rows linked only by `grandparent_id`
        // have no cascade); their relations go with them by trigger.
        sqlx::query("DELETE FROM media WHERE id IN (SELECT id FROM _unused_tree)")
            .execute(&mut *tx)
            .await?;
        deleted += rows.len() as u64;
        tx.commit()
            .await?;
        image_dirs += remove_image_dirs(data_dir, rows).await;
        delete.report(
            i + 1,
            unused
                .len()
                .div_ceil(DELETE_BATCH),
        );
        tokio::task::yield_now().await;
    }

    // Pass 3: people no title links to anymore and nobody favourited.
    let people = orphan_people(conn, cutoff, None).await?;
    let mut deleted_people = 0usize;
    for chunk in people.chunks(DELETE_BATCH) {
        let mut tx = conn
            .begin_with("BEGIN IMMEDIATE")
            .await?;
        let still = orphan_people(&mut tx, cutoff, Some(chunk)).await?;
        deleted_people += still.len();
        deleted += delete_ids(&mut tx, &still).await?;
        tx.commit()
            .await?;
        image_dirs += remove_image_dirs(data_dir, still).await;
        tokio::task::yield_now().await;
    }
    info!(
        titles = deleted_titles,
        people = deleted_people,
        rows = deleted,
        image_dirs,
        "unused items removed"
    );
    Ok(deleted)
}

/// Deletes the media rows `ids` (at most `SQLITE_VAR_LIMIT`); their relations
/// go with them by trigger. Returns how many were deleted.
async fn delete_ids(conn: &mut SqliteConnection, ids: &[Uuid]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut qb = sqlx::QueryBuilder::new("DELETE FROM media WHERE id IN (");
    let mut list = qb.separated(", ");
    for id in ids {
        list.push_bind(id);
    }
    qb.push(")");
    Ok(qb
        .build()
        .execute(&mut *conn)
        .await?
        .rows_affected())
}

/// Removes the image folders of deleted rows, best effort (a folder that is
/// missing or cannot be removed is skipped). Returns how many were removed.
async fn remove_image_dirs(data_dir: &Path, ids: Vec<Uuid>) -> usize {
    let dirs: Vec<PathBuf> = ids
        .into_iter()
        .map(|id| ImageService::image_dir(data_dir, id))
        .collect();
    tokio::task::spawn_blocking(move || {
        dirs.iter()
            .filter(|dir| match std::fs::remove_dir_all(dir) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    warn!("failed to remove image folder {}: {e:#}", dir.display());
                    false
                }
            })
            .count()
    })
    .await
    .unwrap_or(0)
}

async fn create_temp_tables(
    conn: &mut SqliteConnection,
    cutoff: NaiveDateTime,
) -> Result<()> {
    for sql in [
        "CREATE TEMP TABLE IF NOT EXISTS _unused_tree (id TEXT PRIMARY KEY, title_id TEXT NOT NULL)",
        "CREATE TEMP TABLE IF NOT EXISTS _unused_keep (title_id TEXT PRIMARY KEY)",
        "CREATE TEMP TABLE IF NOT EXISTS _unused_recent (id TEXT PRIMARY KEY)",
        "DELETE FROM _unused_recent",
    ] {
        sqlx::query(sql)
            .execute(&mut *conn)
            .await?;
    }

    // Items played recently, from the activity log (ids stored as text).
    let since = cutoff
        .and_utc()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let recent: Vec<Uuid> = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT item_id FROM activity_log WHERE item_id IS NOT NULL AND timestamp >= ?",
    )
    .bind(since)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .filter_map(|id| Uuid::parse_str(&id).ok())
    .collect();
    for chunk in recent.chunks(db::SQLITE_VAR_LIMIT) {
        let mut qb =
            sqlx::QueryBuilder::new("INSERT OR IGNORE INTO _unused_recent (id) ");
        qb.push_values(chunk, |mut b, id| {
            b.push_bind(id);
        });
        qb.build()
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn drop_temp_tables(conn: &mut SqliteConnection) {
    for table in ["_unused_tree", "_unused_keep", "_unused_recent"] {
        sqlx::query(&format!("DROP TABLE IF EXISTS temp.{table}"))
            .execute(&mut *conn)
            .await
            .ok();
    }
}

/// The next `SCAN_BATCH` movies and series after `after`, in id order.
async fn next_titles(
    conn: &mut SqliteConnection,
    after: Option<Uuid>,
) -> Result<Vec<Uuid>> {
    let mut qb = sqlx::QueryBuilder::new(
        "SELECT id FROM media WHERE kind IN ('movie', 'series')",
    );
    if let Some(after) = after {
        qb.push(" AND id > ")
            .push_bind(after);
    }
    qb.push(" ORDER BY id LIMIT ")
        .push_bind(SCAN_BATCH as i64);
    Ok(qb
        .build_query_scalar::<Uuid>()
        .fetch_all(&mut *conn)
        .await?)
}

/// Which of the titles `ids` are unused, and the rows per kind under them.
async fn unused_among(
    conn: &mut SqliteConnection,
    ids: &[Uuid],
    cutoff: NaiveDateTime,
) -> Result<(Vec<Uuid>, Counts)> {
    for sql in ["DELETE FROM _unused_tree", "DELETE FROM _unused_keep"] {
        sqlx::query(sql)
            .execute(&mut *conn)
            .await?;
    }
    for chunk in ids.chunks(db::SQLITE_VAR_LIMIT / 2) {
        let mut qb = sqlx::QueryBuilder::new(
            "INSERT OR IGNORE INTO _unused_tree (id, title_id) ",
        );
        qb.push_values(chunk, |mut b, id| {
            b.push_bind(id)
                .push_bind(id);
        });
        qb.build()
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query(
        "INSERT OR IGNORE INTO _unused_tree (id, title_id) \
         WITH RECURSIVE tree(id, title_id) AS ( \
             SELECT id, title_id FROM _unused_tree \
             UNION SELECT m.id, tree.title_id FROM media m JOIN tree ON m.parent_id = tree.id \
             UNION SELECT m.id, tree.title_id FROM media m JOIN tree ON m.grandparent_id = tree.id \
         ) SELECT id, title_id FROM tree",
    )
    .execute(&mut *conn)
    .await?;

    // Kept: any user data, in a playlist, or played recently (activity log).
    sqlx::query(
        "INSERT OR IGNORE INTO _unused_keep (title_id) \
         SELECT t.title_id FROM _unused_tree t \
         WHERE EXISTS (SELECT 1 FROM user_media_state s WHERE s.media_id = t.id) \
            OR EXISTS (SELECT 1 FROM media_relations r WHERE r.right_media_id = t.id \
                       AND r.role = 'playlist') \
            OR EXISTS (SELECT 1 FROM _unused_recent a WHERE a.id = t.id)",
    )
    .execute(&mut *conn)
    .await?;
    // Kept: added recently, or has a local or WebDAV file (a stream row of either kind, or an indexed file with the
    // title's IMDb id).
    sqlx::query(
        "INSERT OR IGNORE INTO _unused_keep (title_id) \
         SELECT t.title_id FROM _unused_tree t CROSS JOIN media m ON m.id = t.id \
         WHERE (m.id = t.title_id AND (m.created_at >= ?1 \
                OR json_extract(m.external_ids, '$.imdb') IN \
                   (SELECT imdb_id FROM opendal_files WHERE imdb_id IS NOT NULL))) \
            OR (CASE WHEN m.kind = 'stream' AND json_valid(m.stream_info) \
                THEN json_type(m.stream_info, '$.descriptor.Local') IS NOT NULL \
                  OR json_type(m.stream_info, '$.descriptor.Opendal') IS NOT NULL \
                ELSE 0 END)",
    )
    .bind(cutoff)
    .execute(&mut *conn)
    .await?;

    sqlx::query("DELETE FROM _unused_tree WHERE title_id IN (SELECT title_id FROM _unused_keep)")
        .execute(&mut *conn)
        .await?;
    // CROSS JOIN keeps the small temp table on the outside: without
    // statistics on it the planner may otherwise scan all of `media` per batch.
    let counts = sqlx::query_as::<_, (String, i64)>(
        "SELECT m.kind, COUNT(*) FROM _unused_tree t CROSS JOIN media m ON m.id = t.id GROUP BY m.kind",
    )
    .fetch_all(&mut *conn)
    .await?;
    let unused = sqlx::query_scalar::<_, Uuid>(
        "SELECT title_id FROM _unused_tree WHERE id = title_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok((
        unused,
        Counts(
            counts
                .into_iter()
                .collect(),
        ),
    ))
}

/// People (of `among`, or all) no row links to, on either side, that no
/// user has data on (a favourite), added before `cutoff`.
async fn orphan_people(
    conn: &mut SqliteConnection,
    cutoff: NaiveDateTime,
    among: Option<&[Uuid]>,
) -> Result<Vec<Uuid>> {
    let mut qb = sqlx::QueryBuilder::new(
        "SELECT p.id FROM media p WHERE p.kind = 'person' AND p.created_at < ",
    );
    qb.push_bind(cutoff);
    qb.push(
        " AND NOT EXISTS (SELECT 1 FROM media_relations r WHERE r.right_media_id = p.id) \
          AND NOT EXISTS (SELECT 1 FROM media_relations r WHERE r.left_media_id = p.id) \
          AND NOT EXISTS (SELECT 1 FROM user_media_state s WHERE s.media_id = p.id)",
    );
    if let Some(ids) = among {
        qb.push(" AND p.id IN (");
        let mut sep = qb.separated(", ");
        for id in ids {
            sep.push_bind(id);
        }
        qb.push(")");
    }
    Ok(qb
        .build_query_scalar::<Uuid>()
        .fetch_all(&mut *conn)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Media, MediaKind, MediaRelation, RelationRole};
    use sqlx::SqlitePool;
    use std::sync::atomic::AtomicU64;

    async fn insert(
        db: &SqlitePool,
        kind: MediaKind,
        edit: impl FnOnce(&mut Media),
    ) -> Uuid {
        let mut media = Media {
            id: Uuid::new_v4(),
            title: kind.to_string(),
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(format!(
                    "tt{}",
                    Uuid::new_v4().as_u128() % 10_000_000
                ))
                .ok(),
                ..Default::default()
            },
            kind,
            idx: Some(1),
            ..Default::default()
        };
        edit(&mut media);
        Media::upsert(db, &[media.clone()])
            .await
            .unwrap();
        media.id
    }

    async fn link(
        db: &SqlitePool,
        left: Uuid,
        right: Uuid,
        role: Option<RelationRole>,
    ) {
        MediaRelation::upsert(
            db,
            &[MediaRelation {
                left_media_id: left,
                right_media_id: right,
                role,
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    }

    async fn user_data(db: &SqlitePool, media: Uuid, column: &str) {
        sqlx::query(&format!(
            "INSERT INTO user_media_state (user_id, media_id, {column}) VALUES (?, ?, 1)"
        ))
        .bind(Uuid::new_v4())
        .bind(media)
        .execute(db)
        .await
        .unwrap();
    }

    async fn exists(db: &SqlitePool, id: Uuid) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media WHERE id = ?")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap()
            > 0
    }

    /// Gives each of `ids` an image folder with a poster in it.
    fn image_dirs(data_dir: &Path, ids: impl IntoIterator<Item = Uuid>) {
        for id in ids {
            let dir = ImageService::image_dir(data_dir, id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("primary.jpg"), b"jpg").unwrap();
        }
    }

    fn has_image_dir(data_dir: &Path, id: Uuid) -> bool {
        ImageService::image_dir(data_dir, id).exists()
    }

    async fn run(db: &SqlitePool, data_dir: &Path, dry_run: bool) -> u64 {
        let cutoff = Utc::now().naive_utc() - Duration::days(30);
        let progress = ProgressReporter::new(Arc::new(AtomicU64::new(0)));
        let mut conn = db
            .acquire()
            .await
            .unwrap();
        let removed = remove_unused(&mut conn, data_dir, cutoff, dry_run, &progress)
            .await
            .unwrap();
        drop_temp_tables(&mut conn).await;
        removed
    }

    struct Library {
        unused_movie: Uuid,
        unused_series: [Uuid; 3],
        unused_cast: [Uuid; 2],
        kept: Vec<(Uuid, &'static str)>,
    }

    /// One title per keep rule, plus an unused movie and an unused series
    /// whose cast is credited nowhere else. Everything is 60 days old unless
    /// a rule says otherwise.
    async fn library(db: &SqlitePool) -> Library {
        let old = Utc::now().naive_utc() - Duration::days(60);
        let now = Utc::now().naive_utc();
        let mut kept = Vec::new();

        let actor = insert(db, MediaKind::Person, |_| {}).await;
        let guest = insert(db, MediaKind::Person, |_| {}).await;
        let unused_movie = insert(db, MediaKind::Movie, |_| {}).await;
        link(db, unused_movie, actor, Some(RelationRole::Actor)).await;
        let genre = insert(db, MediaKind::Genre, |_| {}).await;
        link(db, unused_movie, genre, None).await;
        let series = insert(db, MediaKind::Series, |_| {}).await;
        let season = insert(db, MediaKind::Season, |m| {
            m.parent_id = Some(series);
            m.grandparent_id = Some(series);
        })
        .await;
        let episode = insert(db, MediaKind::Episode, |m| {
            m.parent_id = Some(season);
            m.grandparent_id = Some(series);
        })
        .await;
        link(db, episode, guest, Some(RelationRole::Actor)).await;

        // Catalog and collection membership and a recent stream lookup do
        // not keep a title.
        let catalog = insert(db, MediaKind::Collection, |_| {}).await;
        link(db, catalog, unused_movie, Some(RelationRole::Catalog)).await;
        let collection = insert(db, MediaKind::Collection, |_| {}).await;
        link(db, collection, series, Some(RelationRole::Collection)).await;
        let playlist = insert(db, MediaKind::Playlist, |_| {}).await;
        let in_playlist = insert(db, MediaKind::Series, |_| {}).await;
        let listed_season = insert(db, MediaKind::Season, |m| {
            m.parent_id = Some(in_playlist);
            m.grandparent_id = Some(in_playlist);
        })
        .await;
        let listed_episode = insert(db, MediaKind::Episode, |m| {
            m.parent_id = Some(listed_season);
            m.grandparent_id = Some(in_playlist);
        })
        .await;
        link(db, playlist, listed_episode, Some(RelationRole::Playlist)).await;
        kept.push((in_playlist, "an episode in a playlist"));

        let favourite = insert(db, MediaKind::Movie, |_| {}).await;
        user_data(db, favourite, "favorite").await;
        kept.push((favourite, "a favourite"));
        let watched = insert(db, MediaKind::Series, |_| {}).await;
        let watched_season = insert(db, MediaKind::Season, |m| {
            m.parent_id = Some(watched);
            m.grandparent_id = Some(watched);
        })
        .await;
        let watched_episode = insert(db, MediaKind::Episode, |m| {
            m.parent_id = Some(watched_season);
            m.grandparent_id = Some(watched);
        })
        .await;
        user_data(db, watched_episode, "play_count").await;
        kept.push((watched, "a played episode"));
        let ignored = insert(db, MediaKind::Movie, |_| {}).await;
        user_data(db, ignored, "ignored").await;
        kept.push((ignored, "ignored"));

        let local = insert(db, MediaKind::Movie, |_| {}).await;
        insert(db, MediaKind::Stream, |m| {
            m.parent_id = Some(local);
            m.stream_info = Some(crate::stream::StreamInfo {
                descriptor: crate::stream::StreamDescriptor::Local(
                    "/media/a.mkv".into(),
                ),
                ..Default::default()
            });
        })
        .await;
        kept.push((local, "a local file"));

        let added = insert(db, MediaKind::Movie, |_| {}).await;
        kept.push((added, "added recently"));
        let played = insert(db, MediaKind::Movie, |_| {}).await;
        db::ActivityLog::insert(
            db,
            &Uuid::new_v4(),
            "user",
            "VideoPlayback",
            None,
            None,
            None,
            None,
            None,
            Some(db::ActivityItem {
                id: &played,
                name: "Played",
            }),
        )
        .await
        .unwrap();
        kept.push((played, "played recently (activity log)"));

        let fan_favourite = insert(db, MediaKind::Person, |_| {}).await;
        user_data(db, fan_favourite, "favorite").await;
        kept.push((fan_favourite, "a favourite person"));
        let credited = insert(db, MediaKind::Person, |_| {}).await;
        link(db, favourite, credited, Some(RelationRole::Actor)).await;
        kept.push((credited, "credited on a kept title"));

        sqlx::query("UPDATE media SET created_at = ?")
            .bind(old)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET created_at = ? WHERE id = ?")
            .bind(now)
            .bind(added)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("UPDATE media SET streams_refreshed_at = ? WHERE id = ?")
            .bind(now)
            .bind(unused_movie)
            .execute(db)
            .await
            .unwrap();

        Library {
            unused_movie,
            unused_series: [series, season, episode],
            unused_cast: [actor, guest],
            kept,
        }
    }

    #[tokio::test]
    async fn removes_unused_titles_their_episodes_links_and_people() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let lib = library(db).await;
        let data = tempfile::tempdir().unwrap();
        let unused: Vec<Uuid> = std::iter::once(lib.unused_movie)
            .chain(lib.unused_series)
            .chain(lib.unused_cast)
            .collect();
        image_dirs(
            data.path(),
            unused
                .iter()
                .copied()
                .chain(
                    lib.kept
                        .iter()
                        .map(|(id, _)| *id),
                ),
        );

        assert!(run(db, data.path(), false).await > 0);

        for &id in &unused {
            assert!(!exists(db, id).await, "{id} should be removed");
            assert!(
                !has_image_dir(data.path(), id),
                "image folder of removed {id} is left behind"
            );
        }
        let left_behind: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_relations r \
             WHERE NOT EXISTS (SELECT 1 FROM media m WHERE m.id = r.left_media_id)",
        )
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(
            left_behind, 0,
            "relations of removed titles are left behind"
        );
        for (id, why) in &lib.kept {
            assert!(
                exists(db, *id).await,
                "title kept for being {why} was removed"
            );
            assert!(
                has_image_dir(data.path(), *id),
                "image folder of the title kept for being {why} was removed"
            );
        }
        let fk_errors = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(db)
            .await
            .unwrap()
            .len();
        assert_eq!(fk_errors, 0);
    }

    #[tokio::test]
    async fn dry_run_removes_nothing() {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let db = &guard
            .0
            .db;
        let lib = library(db).await;
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
            .fetch_one(db)
            .await
            .unwrap();

        let data = tempfile::tempdir().unwrap();
        image_dirs(data.path(), [lib.unused_movie]);

        assert_eq!(run(db, data.path(), true).await, 0);

        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
            .fetch_one(db)
            .await
            .unwrap();
        assert_eq!(before, after);
        assert!(exists(db, lib.unused_movie).await);
        assert!(has_image_dir(data.path(), lib.unused_movie));
    }

    #[tokio::test]
    async fn registered_without_a_trigger() {
        let (_server, guard) = crate::integration_test::new_test_server()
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
            .get("removeunuseditems")
            .expect("task is registered");
        assert!(
            view.task
                .destructive()
        );
        let triggers = db::TaskTrigger::get_all(
            &guard
                .0
                .db,
        )
        .await
        .unwrap();
        assert!(
            !triggers
                .iter()
                .any(|t| t
                    .task_id
                    .eq_ignore_ascii_case("RemoveUnusedItems"))
        );
    }
}
