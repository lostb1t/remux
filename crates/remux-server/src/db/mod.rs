use anyhow::Result;
use serde::{Deserialize, Serialize};
use sqlx::{
    ConnectOptions as _, SqlitePool,
    sqlite::{
        SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
    },
};
use std::{str::FromStr, time::Duration};
use tracing::{info, warn};
use uuid::Uuid;
pub mod activity;
pub mod api_key;
pub mod auth;
pub mod image;
pub mod iptv;
pub mod media;
pub mod recording_series_timer;
pub mod recording_timer;
pub mod settings;
pub mod stream_group;
pub mod task;
pub mod title_search;
pub mod translation;
pub mod user;
pub mod user_media_tracker;
pub mod webhook;
pub use activity::*;
pub use api_key::*;
pub use image::*;
pub use iptv::*;
pub use media::*;
pub use recording_series_timer::*;
pub use recording_timer::*;
pub use settings::*;
pub use stream_group::*;
pub use task::*;
pub use translation::*;
pub use user::*;
pub use user_media_tracker::*;
pub use webhook::*;

/// Default `mmap_size` (8 GiB). It only reserves address space: the mapped
/// pages live in the OS page cache, shared and reclaimable, not in this
/// process's heap. It should cover the whole database file, so reads are
/// served from the mapping instead of a `pread` and a copy per page.
pub const DEFAULT_MMAP_SIZE: u64 = 8 << 30;

/// Where SQLite keeps temp b-trees and sort runs (`SQLITE_TEMP_STORE`).
///
/// `memory` (the default) keeps them on the heap, which is fastest but lets one
/// large sort grow the process by hundreds of MiB. `file` uses temp files in
/// `SQLITE_TMPDIR`; they stay in the page cache until they outgrow it, so RAM
/// is bounded at a small cost in speed.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    strum_macros::Display,
    strum_macros::EnumString,
    serde_with::DeserializeFromStr,
    serde_with::SerializeDisplay,
)]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum TempStore {
    #[default]
    Memory,
    File,
}

pub async fn connect(url: &str, slow_query_threshold_ms: u64) -> Result<SqlitePool> {
    connect_with_mmap_size(
        url,
        slow_query_threshold_ms,
        DEFAULT_MMAP_SIZE,
        TempStore::default(),
    )
    .await
}

pub async fn connect_with_mmap_size(
    url: &str,
    slow_query_threshold_ms: u64,
    mmap_size: u64,
    temp_store: TempStore,
) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::from_str(url)?
        .journal_mode(SqliteJournalMode::Wal)
        // Once a checkpoint resets the WAL, truncate the file back to 64 MiB
        // instead of keeping a write burst's high-water mark on disk forever.
        .pragma("journal_size_limit", "67108864")
        .synchronous(SqliteSynchronous::Normal)
        .pragma("wal_autocheckpoint", "1000")
        // Reads go through the mmap, so a small per-connection page cache is
        // enough (4 MiB, times 5 connections).
        .pragma("cache_size", "-4096")
        .pragma("mmap_size", mmap_size.to_string())
        .pragma("temp_store", temp_store.to_string())
        // Allow up to 10s of retrying when blocked by another connection's
        // write lock. This is what makes wal_checkpoint(TRUNCATE) actually
        // wait for in-flight reads to finish instead of giving up immediately.
        .busy_timeout(Duration::from_secs(10))
        .log_slow_statements(
            log::LevelFilter::Warn,
            Duration::from_millis(slow_query_threshold_ms),
        );
    // In-memory SQLite databases are per-connection; a pool with >1 connection
    // gives each connection its own independent database, making inserts on one
    // connection invisible to queries on another. Cap to 1 for :memory: URLs.
    let max_conns = if url.contains(":memory:") { 1 } else { 5 };
    Ok(SqlitePoolOptions::new()
        .max_connections(max_conns)
        .connect_with(opts)
        .await?)
}

const LAST_PRE_SQUASH: i64 = 202606140004; // last migration on main before this PR
const SQUASH_VERSION: i64 = 202606140005; // squash migration version

async fn prepare_squash(pool: &SqlitePool) -> Result<()> {
    let last: Option<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations \
         WHERE success = TRUE ORDER BY version DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    match last {
        None => {}
        Some(v) if v < LAST_PRE_SQUASH => anyhow::bail!(
            "Database schema is outdated. Please update to remux v0.8.0 first, \
             then upgrade to this version."
        ),
        Some(v) if v < SQUASH_VERSION => {
            sqlx::query("DELETE FROM _sqlx_migrations")
                .execute(pool)
                .await?;
        }
        Some(_) => {
            // The squash migration may be edited (e.g. to update seed data).
            // Patch the stored checksum to match the current file so sqlx
            // accepts it without re-executing the migration.
            if let Some(m) = sqlx::migrate!("./migrations")
                .migrations
                .iter()
                .find(|m| m.version == SQUASH_VERSION)
            {
                sqlx::query(
                    "UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?",
                )
                .bind(
                    m.checksum
                        .as_ref(),
                )
                .bind(SQUASH_VERSION)
                .execute(pool)
                .await?;
            }
        }
    }
    Ok(())
}

/// Fixed bugs in this migration's own SQL after it had already shipped (a
/// 3+-way duplicate cluster sharing one relation target, then a loser whose
/// winner was itself a loser — see the file's current comments for the
/// fixes). Installs where it already ran successfully before a fix must not
/// be told "previously applied but has been modified" on upgrade: patch the
/// stored checksum to match the corrected file, exactly like `prepare_squash`
/// does for the squash migration, so they're treated as already-satisfied
/// rather than re-run or rejected. Installs where it never succeeded (the
/// bugs above, or brand new) are unaffected — they just run the fixed
/// version fresh.
const DEDUPE_EXTERNAL_IDS_VERSION: i64 = 202609080001;

async fn patch_migration_checksum(pool: &SqlitePool, version: i64) -> Result<()> {
    let already_succeeded: Option<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version = ? AND success = TRUE",
    )
    .bind(version)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some(_) = already_succeeded else {
        return Ok(());
    };
    if let Some(m) = sqlx::migrate!("./migrations")
        .migrations
        .iter()
        .find(|m| m.version == version)
    {
        sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
            .bind(
                m.checksum
                    .as_ref(),
            )
            .bind(version)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Delete `media_images` rows whose item is gone while migration 202611290002
/// is pending. Purges run with foreign keys off and can leave such rows; that
/// migration copies the table into one with a foreign key, inside a
/// transaction where foreign keys can't be turned off, so it fails on them.
async fn drop_orphan_images(pool: &SqlitePool) -> Result<()> {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('media_images')")
            .fetch_all(pool)
            .await?;
    // No table on a fresh database; `language` arrives with that migration.
    if columns.is_empty()
        || columns
            .iter()
            .any(|c| c == "language")
    {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM media_images WHERE media_id NOT IN (SELECT id FROM media)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn migrate(pool: &SqlitePool) -> Result<()> {
    prepare_squash(pool).await?;
    patch_migration_checksum(pool, DEDUPE_EXTERNAL_IDS_VERSION).await?;
    drop_orphan_images(pool).await?;
    sqlx::migrate!("./migrations")
        .set_ignore_missing(true)
        .run(pool)
        .await?;

    migrate_channel_ids(pool).await?;
    if let Err(e) = backfill_user_media_raw(pool).await {
        warn!(error = %e, "failed to backfill user_media_state.media_raw");
    }
    vacuum_if_needed(pool).await?;
    // Ensure query-planner statistics are fresh on every startup. PRAGMA optimize
    // only re-analyzes tables/indexes where stats are significantly out of date,
    // so it is fast on subsequent startups and repairs any stale stats from
    // installs that pre-date the per-task PRAGMA optimize.
    sqlx::query("PRAGMA optimize")
        .execute(pool)
        .await?;
    Ok(())
}

async fn vacuum_if_needed(pool: &SqlitePool) -> Result<()> {
    let freelist: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    if freelist > 50_000 {
        info!(
            freelist_pages = freelist,
            "vacuuming database to reclaim freed pages"
        );
        let mut conn = pool
            .acquire()
            .await?;
        vacuum_with_file_temp_store(&mut conn).await?;
    }
    Ok(())
}

/// VACUUM rebuilds the whole database through temp storage, which with
/// `temp_store = memory` can take as much heap as the database is large. Run
/// it with file-backed temp storage, then restore whatever the pool is
/// configured with (`SQLITE_TEMP_STORE`), even if VACUUM failed.
async fn vacuum_with_file_temp_store(conn: &mut sqlx::SqliteConnection) -> Result<()> {
    let configured: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(&mut *conn)
        .await?;
    sqlx::query("PRAGMA temp_store = FILE")
        .execute(&mut *conn)
        .await?;
    let vacuumed = sqlx::query("VACUUM")
        .execute(&mut *conn)
        .await;
    sqlx::query(&format!("PRAGMA temp_store = {configured}"))
        .execute(&mut *conn)
        .await?;
    vacuumed?;
    Ok(())
}

/// Populate `user_media_state.media_raw` for rows written before it existed,
/// and rebuild rows still holding the old full-JSON format (starts with `{`)
/// into the compact `identity_key()` format matching now expects — see
/// `MediaIdRaw::identity_key` for why the format changed. Idempotent: once
/// every row is in the new format, both `WHERE` guards below match nothing.
pub(crate) async fn backfill_user_media_raw(pool: &SqlitePool) -> Result<()> {
    // Old-JSON rows can be converted in place — the identity was already
    // fully captured at write time, so this needs no live `media` row.
    // That matters: this is what makes orphaned rows recoverable too — the
    // exact rows a library purge leaves behind, where `media_id` no longer
    // resolves to anything and a `Media::get_by_id`-based rebuild (below)
    // would just skip them, leaving them permanently unmatchable once the
    // item is reimported under a new id.
    let json_rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT user_id, media_id, media_raw FROM user_media_state WHERE media_raw LIKE '{%'",
    )
    .fetch_all(pool)
    .await?;

    for (user_id, media_id, old_json) in json_rows {
        let Ok(raw) = serde_json::from_str::<MediaIdRaw>(&old_json) else {
            continue;
        };
        let Some(raw_json) = raw.identity_key() else {
            continue;
        };
        sqlx::query(
            "UPDATE user_media_state SET media_raw = ? WHERE user_id = ? AND media_id = ?",
        )
        .bind(raw_json)
        .bind(user_id)
        .bind(media_id)
        .execute(pool)
        .await
        .ok();
    }

    // NULL rows have no stored identity to transcode — the only source left
    // is the current media row, so these can only be backfilled while it
    // still exists. Rows whose media has since been purged stay NULL; there
    // is no data left to derive an identity from.
    let null_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT user_id, media_id FROM user_media_state WHERE media_raw IS NULL",
    )
    .fetch_all(pool)
    .await?;

    for (user_id, media_id) in null_rows {
        let Ok(Some(media)) = Media::get_by_id(pool, &media_id).await else {
            continue;
        };
        let ancestor_ext = user::load_ancestor_ext(pool, &media).await;
        let raw = media.identity_raw(ancestor_ext.as_ref());
        let Some(raw_json) = raw.identity_key() else {
            continue;
        };
        sqlx::query(
            "UPDATE user_media_state SET media_raw = ? WHERE user_id = ? AND media_id = ?",
        )
        .bind(raw_json)
        .bind(user_id)
        .bind(media_id)
        .execute(pool)
        .await
        .ok();
    }

    Ok(())
}

/// One-time startup migration: re-key all `tv_channel` rows from the old
/// tvg-id/name-based UUID scheme to a URL-based UUID scheme (matching Jellyfin).
///
/// The old scheme collapsed channels that shared a `tvg-id` (e.g. SD/HD/4K
/// variants) into one row.  The new scheme seeds the UUID on the stream URL so
/// every distinct URL gets its own channel, preserving user settings across the
/// scheme change instead of wiping them on the next IPTV refresh.
///
/// Runs at most once (guarded by the `channel_id_scheme_v2_migrated` settings
/// key).  For ~20 k channels the migration completes in under 20 seconds on
/// slow hardware.
pub async fn migrate_channel_ids(pool: &SqlitePool) -> Result<()> {
    if Settings::get(pool, "channel_id_scheme_v2_migrated")
        .await?
        .is_some()
    {
        return Ok(());
    }

    // Fetch every tv_channel that has both an iptv_source_id and a stream URL.
    // Channels missing either cannot be re-keyed and are left unchanged.
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        title: String,
        tvg_id: Option<String>,
        iptv_source_id: String,
        stream_url: String,
    }
    let rows = sqlx::query_as::<_, Row>(
        "SELECT
             id,
             title,
             tvg_id,
             json_extract(external_ids, '$.iptv_source_id') AS iptv_source_id,
             json_extract(stream_info,  '$.descriptor.Http.url') AS stream_url
         FROM media
         WHERE kind = 'tv_channel'
           AND json_extract(external_ids, '$.iptv_source_id') IS NOT NULL
           AND json_extract(stream_info,  '$.descriptor.Http.url') IS NOT NULL
           AND json_extract(stream_info,  '$.descriptor.Http.url') != ''",
    )
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        Settings::set(pool, "channel_id_scheme_v2_migrated", "1").await?;
        return Ok(());
    }

    // Compute (old_uuid, new_uuid) pairs.
    let mut pairs: Vec<(Uuid, Uuid)> = Vec::with_capacity(rows.len());
    for row in &rows {
        let Ok(addon_id) = Uuid::try_parse(&row.iptv_source_id) else {
            continue;
        };
        let tvg_key = row
            .tvg_id
            .as_deref()
            .unwrap_or(&row.title);
        let old_id = Uuid::new_v5(&addon_id, tvg_key.as_bytes());
        // Skip rows that don't match the expected old UUID — they were already
        // migrated or created by a different scheme.
        if old_id != row.id {
            continue;
        }
        let new_id = Uuid::new_v5(
            &addon_id,
            row.stream_url
                .as_bytes(),
        );
        if old_id == new_id {
            continue;
        }
        pairs.push((old_id, new_id));
    }

    if pairs.is_empty() {
        Settings::set(pool, "channel_id_scheme_v2_migrated", "1").await?;
        return Ok(());
    }

    info!(
        count = pairs.len(),
        "migrating IPTV channel UUIDs to URL-based scheme"
    );

    // Acquire a dedicated connection: PRAGMA foreign_keys is connection-scoped.
    let mut conn = pool
        .acquire()
        .await?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await?;

    let result: Result<()> = async {
        // Process 200 channels per batch to stay under SQLite's 999-param limit.
        // Each batch fires 5 CASE-WHEN UPDATE statements (one per FK column) plus
        // a WAL checkpoint to keep WAL size bounded during large migrations.
        const BATCH: usize = 200;
        for chunk in pairs.chunks(BATCH) {
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut *conn)
                .await?;

            // Helper: build and execute one CASE-WHEN UPDATE for a given table/column.
            // UPDATE <table> SET <col> = CASE <col> WHEN old THEN new ... END WHERE <col> IN (...)
            macro_rules! rename_col {
                ($table:expr, $col:expr) => {{
                    let mut sql =
                        format!("UPDATE {} SET {} = CASE {}", $table, $col, $col);
                    for _ in chunk {
                        sql.push_str(" WHEN ? THEN ?");
                    }
                    sql.push_str(" END WHERE ");
                    sql.push_str($col);
                    sql.push_str(" IN (");
                    for i in 0..chunk.len() {
                        if i > 0 {
                            sql.push(',');
                        }
                        sql.push('?');
                    }
                    sql.push(')');

                    let mut q = sqlx::query(&sql);
                    for (old, new) in chunk {
                        q = q
                            .bind(old)
                            .bind(new);
                    }
                    for (old, _) in chunk {
                        q = q.bind(old);
                    }
                    q.execute(&mut *conn)
                        .await?;
                }};
            }

            // Child FK columns first, then the PK itself.
            rename_col!("media", "parent_id");
            rename_col!("media_relations", "right_media_id");
            rename_col!("media_images", "media_id");
            rename_col!("media_tags", "media_id");
            rename_col!("media", "id");

            sqlx::query("COMMIT")
                .execute(&mut *conn)
                .await?;

            sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
                .execute(&mut *conn)
                .await
                .ok();
        }
        Ok(())
    }
    .await;

    // Always restore FK enforcement before returning.
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .ok();

    result?;

    Settings::set(pool, "channel_id_scheme_v2_migrated", "1").await?;
    info!("IPTV channel UUID migration complete");
    Ok(())
}

pub async fn checkpoint_db(pool: &SqlitePool) {
    if let Err(e) = sqlx::query("PRAGMA wal_checkpoint(FULL)")
        .execute(pool)
        .await
    {
        tracing::warn!(error = %e, "WAL checkpoint failed");
    }
}

#[derive(
    Copy,
    Serialize,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Deserialize,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "PascalCase")]
#[derive(::schemars::JsonSchema)]
pub enum SortOrder {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum ScrollDirection {
    Horizontal,
    Vertical,
}

pub struct FilterResult<T> {
    pub records: Vec<T>,
    pub total_count: usize,
}

trait QueryBuilderExt<'q> {
    fn push_in<T>(&mut self, column: &str, values: &'q Vec<T>)
    where
        T: Send
            + Sync
            + for<'a> sqlx::Encode<'a, sqlx::Sqlite>
            + sqlx::Type<sqlx::Sqlite>
            + 'q;
}

impl<'q> QueryBuilderExt<'q> for sqlx::QueryBuilder<'q, sqlx::Sqlite> {
    fn push_in<T>(&mut self, column: &str, values: &'q Vec<T>)
    where
        T: Send
            + Sync
            + for<'a> sqlx::Encode<'a, sqlx::Sqlite>
            + sqlx::Type<sqlx::Sqlite>
            + 'q,
    {
        if values.is_empty() {
            return;
        };

        self.push(" AND ");
        self.push(column);
        self.push(" IN (");

        let mut separated = self.separated(", ");
        for v in values {
            separated.push_bind(v);
        }

        self.push(")");
    }
}

#[cfg(test)]
mod tests {
    /// Reads should be served from the mmap rather than a small page cache,
    /// and the bundled SQLite must not clamp the mapping to its 2 GB default
    /// ceiling (`SQLITE_MAX_MMAP_SIZE`, raised in `.cargo/config.toml`).
    #[tokio::test]
    async fn pool_connections_map_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path()
                .join("db.sqlite")
                .display()
        );
        let db = super::connect(&url, 10_000)
            .await
            .unwrap();
        let mut conn = db
            .acquire()
            .await
            .unwrap();
        let mmap_size: i64 = sqlx::query_scalar("PRAGMA mmap_size")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(mmap_size as u64, super::DEFAULT_MMAP_SIZE);
        let cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(cache_size, -4096);
        drop(conn);

        let db =
            super::connect_with_mmap_size(&url, 10_000, 0, super::TempStore::default())
                .await
                .unwrap();
        let mmap_size: i64 = sqlx::query_scalar("PRAGMA mmap_size")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(mmap_size, 0, "SQLITE_MMAP_SIZE=0 turns mmap off");
    }

    async fn temp_store_after_vacuum(temp_store: super::TempStore) -> (i64, i64) {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path()
                .join("db.sqlite")
                .display()
        );
        let db = super::connect_with_mmap_size(&url, 10_000, 0, temp_store)
            .await
            .unwrap();
        let mut conn = db
            .acquire()
            .await
            .unwrap();
        let before: i64 = sqlx::query_scalar("PRAGMA temp_store")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        super::vacuum_with_file_temp_store(&mut conn)
            .await
            .unwrap();
        let after: i64 = sqlx::query_scalar("PRAGMA temp_store")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        (before, after)
    }

    /// `SQLITE_TEMP_STORE=memory` (the default) sets `temp_store = 2` on every
    /// pool connection, and VACUUM's switch to file temp storage puts it back.
    #[tokio::test]
    async fn temp_store_memory_is_applied_and_restored_after_vacuum() {
        assert_eq!(super::TempStore::default(), super::TempStore::Memory);
        assert_eq!(
            temp_store_after_vacuum(super::TempStore::Memory).await,
            (2, 2)
        );
    }

    /// `SQLITE_TEMP_STORE=file` sets `temp_store = 1`, and VACUUM leaves it at 1
    /// instead of switching the connection back to memory.
    #[tokio::test]
    async fn temp_store_file_is_applied_and_kept_after_vacuum() {
        assert_eq!(
            temp_store_after_vacuum(super::TempStore::File).await,
            (1, 1)
        );
    }

    /// SQL in this crate names media kinds as string literals (`kind = 'movie'`,
    /// `kind IN ('season', 'episode')`). Each must be a value `MediaKind` (or
    /// `OpendalKind`, for `opendal_files.media_kind`) actually stores, or a
    /// renamed variant would silently make a query match nothing.
    #[test]
    fn media_kind_literals_in_sql_are_real_kinds() {
        use std::str::FromStr;
        let kind_list = regex::Regex::new(
            r"(\w*kind)\s*(?:=|!=|<>|IN|NOT IN)\s*\(?\s*((?:'[a-z_]+'\s*,?\s*)+)",
        )
        .unwrap();
        let literal = regex::Regex::new(r"'([a-z_]+)'").unwrap();
        let mut checked = 0;
        let mut bad = vec![];
        let mut stack = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry
                    .unwrap()
                    .path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path
                    .extension()
                    .is_none_or(|e| e != "rs")
                {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                for found in kind_list.captures_iter(&source) {
                    let column = &found[1];
                    for value in literal.captures_iter(&found[2]) {
                        let value = &value[1];
                        let known = match column {
                            "media_kind" => {
                                crate::addons::opendal::OpendalKind::from_str(value)
                                    .is_ok()
                            }
                            c if c.ends_with("kind")
                                && c != "program_kind"
                                && c != "collection_kind" =>
                            {
                                super::MediaKind::from_str(value).is_ok()
                            }
                            _ => true,
                        };
                        checked += 1;
                        if !known {
                            bad.push(format!(
                                "{}: {column} = '{value}'",
                                path.display()
                            ));
                        }
                    }
                }
            }
        }
        assert!(
            checked > 50,
            "the scan found the SQL kind literals ({checked})"
        );
        assert!(bad.is_empty(), "unknown kinds in SQL: {bad:#?}");
    }

    #[tokio::test]
    async fn pool_connections_limit_the_wal_size() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path()
                .join("db.sqlite")
                .display()
        );
        let db = super::connect(&url, 10_000)
            .await
            .unwrap();
        let mut conn = db
            .acquire()
            .await
            .unwrap();
        let limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(limit, 64 << 20);
    }

    /// X shares an imdb id with Y, and Y a tmdb id with Z, so the dedupe maps
    /// X -> Y -> Z. X's season must end up under Z, not under Y (itself a
    /// loser, whose delete would cascade the season away).
    #[tokio::test]
    async fn dedupe_follows_winner_chains() {
        let db = super::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        // Schema as it was right before the dedupe, while duplicates could exist.
        let mut pre_dedupe = sqlx::migrate!("./migrations");
        pre_dedupe.migrations = pre_dedupe
            .migrations
            .iter()
            .filter(|m| m.version < super::DEDUPE_EXTERNAL_IDS_VERSION)
            .cloned()
            .collect();
        pre_dedupe
            .run(&db)
            .await
            .unwrap();
        sqlx::raw_sql(
            r#"
            INSERT INTO media (id, title, kind, external_ids, created_at, updated_at) VALUES
                ('z', 'Show', 'series', '{"tmdb": 1}', '2026-01-01', '2026-01-01'),
                ('y', 'Show', 'series', '{"tmdb": 1, "imdb": "tt1"}', '2026-01-02', '2026-01-02'),
                ('x', 'Show', 'series', '{"imdb": "tt1"}', '2026-01-03', '2026-01-03');
            INSERT INTO media (id, title, kind, parent_id, created_at, updated_at) VALUES
                ('season', 'Season 1', 'season', 'x', '2026-01-03', '2026-01-03');
            "#,
        )
        .execute(&db)
        .await
        .unwrap();

        sqlx::raw_sql(include_str!(
            "../../migrations/202609080001_dedupe_movie_series_external_ids.sql"
        ))
        .execute(&db)
        .await
        .unwrap();

        let parent: Option<String> =
            sqlx::query_scalar("SELECT parent_id FROM media WHERE id = 'season'")
                .fetch_optional(&db)
                .await
                .unwrap();
        assert_eq!(parent.as_deref(), Some("z"));
    }

    /// Purges run with foreign keys off and can leave `media_images` rows
    /// whose item is gone. Migration 202611290002 rebuilds that table with a
    /// foreign key; the upgrade must not fail on them.
    #[tokio::test]
    async fn upgrade_drops_images_of_missing_items() {
        let db = super::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        let mut before = sqlx::migrate!("./migrations");
        before.migrations = before
            .migrations
            .iter()
            .filter(|m| m.version < 202611290002)
            .cloned()
            .collect();
        before
            .run(&db)
            .await
            .unwrap();
        sqlx::raw_sql(
            r#"
            INSERT INTO media (id, title, kind, created_at, updated_at) VALUES
                ('kept', 'Movie', 'movie', '2026-01-01', '2026-01-01');
            PRAGMA foreign_keys = OFF;
            INSERT INTO media_images (id, media_id, image_type, path) VALUES
                ('kept-poster', 'kept', 'Primary', 'kept.jpg'),
                ('gone-poster', 'gone', 'Primary', 'gone.jpg');
            PRAGMA foreign_keys = ON;
            "#,
        )
        .execute(&db)
        .await
        .unwrap();

        super::migrate(&db)
            .await
            .unwrap();

        let images: Vec<String> = sqlx::query_scalar("SELECT id FROM media_images")
            .fetch_all(&db)
            .await
            .unwrap();
        assert_eq!(images, ["kept-poster"]);
    }

    /// Series of which only specials were left get the played mark they never
    /// got; one with a regular episode left does not.
    #[tokio::test]
    async fn upgrade_marks_series_played_without_their_specials() {
        let db = super::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        let mut before = sqlx::migrate!("./migrations");
        before.migrations = before
            .migrations
            .iter()
            .filter(|m| m.version < 202612280001)
            .cloned()
            .collect();
        before
            .run(&db)
            .await
            .unwrap();
        sqlx::raw_sql(
            r#"
            INSERT INTO media (id, title, kind, grandparent_id, parent_idx, idx, created_at, updated_at) VALUES
                ('done', 'Done', 'series', NULL, NULL, NULL, '2026-01-01', '2026-01-01'),
                ('done-s', 'S0E1', 'episode', 'done', 0, 1, '2026-01-01', '2026-01-01'),
                ('done-1', 'S1E1', 'episode', 'done', 1, 1, '2026-01-01', '2026-01-01'),
                ('fav', 'Favourite', 'series', NULL, NULL, NULL, '2026-01-01', '2026-01-01'),
                ('fav-s', 'S0E1', 'episode', 'fav', 0, 1, '2026-01-01', '2026-01-01'),
                ('fav-1', 'S1E1', 'episode', 'fav', 1, 1, '2026-01-01', '2026-01-01'),
                ('busy', 'Busy', 'series', NULL, NULL, NULL, '2026-01-01', '2026-01-01'),
                ('busy-s', 'S0E1', 'episode', 'busy', 0, 1, '2026-01-01', '2026-01-01'),
                ('busy-1', 'S1E1', 'episode', 'busy', 1, 1, '2026-01-01', '2026-01-01'),
                ('busy-2', 'S1E2', 'episode', 'busy', 1, 2, '2026-01-01', '2026-01-01');
            INSERT INTO user_media_state (user_id, media_id, favorite, play_count, played_at) VALUES
                ('me', 'done-1', 0, 1, '2026-02-01'),
                ('me', 'fav', 1, 0, NULL),
                ('me', 'fav-1', 0, 2, '2026-03-01'),
                ('me', 'busy-1', 0, 1, '2026-02-01');
            "#,
        )
        .execute(&db)
        .await
        .unwrap();

        super::migrate(&db)
            .await
            .unwrap();

        let series: Vec<(String, i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT media_id, favorite, play_count, played_at FROM user_media_state \
             WHERE media_id IN ('done', 'fav', 'busy') ORDER BY media_id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            series,
            [
                ("done".into(), 0, 1, Some("2026-02-01".into())),
                ("fav".into(), 1, 1, Some("2026-03-01".into())),
            ]
        );
    }
}
