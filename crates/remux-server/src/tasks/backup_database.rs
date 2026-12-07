//! Writes a consistent copy of the database to a backup directory while the
//! server keeps running, checks the copy, and keeps the newest few.
//!
//! The copy is made with `VACUUM INTO`, which reads the database inside one
//! read transaction: in WAL mode writers carry on, and the copy is a
//! snapshot of a single moment (a plain file copy of a WAL database is not).
//! The copy is written as `<name>.partial`, opened read-only and checked with
//! `PRAGMA quick_check`, and only then renamed to `<name>`, so a file named
//! `remux-*.db` in the backup directory is always a complete, checked copy.
//!
//! Before copying, the run checks that the backup directory's volume has room
//! for the whole database plus a margin, and skips with an error if not, so a
//! backup never fills the volume the live database may share.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{Connection, SqliteConnection, SqlitePool, sqlite::SqliteConnectOptions};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{info, warn};

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::{AppContext, db};

const PREFIX: &str = "remux-";
const SUFFIX: &str = ".db";
const PARTIAL_SUFFIX: &str = ".db.partial";
const DEFAULT_KEEP: i32 = 3;
/// Extra room required beyond the database size, as a fraction of it.
const SPACE_MARGIN_DIVISOR: u64 = 10;

pub struct BackupDatabaseTask;

#[async_trait]
impl Task for BackupDatabaseTask {
    fn key(&self) -> &str {
        "BackupDatabase"
    }

    fn name(&self) -> &str {
        "Backup Database"
    }

    fn description(&self) -> &str {
        "Writes a consistent copy of the database to the backup directory while the server \
         keeps running, checks the copy, and deletes the oldest copies beyond the number to keep."
    }

    fn short_description(&self) -> &str {
        "Copies the database to the backup directory"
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
        let cfg = db::Settings::get_config_or_default(&ctx.db).await;
        let dir = backup_dir(
            cfg.database_backup_path
                .as_deref(),
            &ctx.config
                .data_dir,
        );
        let keep = cfg
            .database_backup_keep
            .unwrap_or(DEFAULT_KEEP)
            .max(1) as usize;

        backup(&ctx.db, &dir, keep, Utc::now(), &progress, free_space).await?;
        progress.set(100.0);
        Ok(LibraryChange::Unchanged)
    }
}

/// The configured directory, or `<data dir>/backups` when none is set.
fn backup_dir(configured: Option<&str>, data_dir: &Path) -> PathBuf {
    match configured.map(str::trim) {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => data_dir.join("backups"),
    }
}

/// Writes `remux-<UTC time>.db` into `dir`, checks it, and deletes the oldest
/// backups beyond `keep`. Returns the path of the new backup. Fails without
/// writing anything when `space` reports too little room in `dir`.
async fn backup(
    pool: &SqlitePool,
    dir: &Path,
    keep: usize,
    now: DateTime<Utc>,
    progress: &ProgressReporter,
    space: fn(&Path) -> Option<u64>,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("creating backup directory {}", dir.display()))?;
    remove_partials(dir).await;

    let db_bytes = database_bytes(pool).await?;
    ensure_room(dir, db_bytes, space(dir))?;

    let name = format!("{PREFIX}{}", now.format("%Y%m%dT%H%M%S%.3fZ"));
    let partial = dir.join(format!("{name}{PARTIAL_SUFFIX}"));
    let target = dir.join(format!("{name}{SUFFIX}"));
    let path = partial
        .to_str()
        .context("backup path is not valid UTF-8")?;

    let started = std::time::Instant::now();
    progress.set(5.0);
    if let Err(e) = sqlx::query("VACUUM INTO ?")
        .bind(path)
        .execute(pool)
        .await
    {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(e).context("writing the database copy");
    }
    let copied = started.elapsed();
    progress.set(70.0);

    if let Err(e) = check(&partial).await {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(e);
    }
    progress.set(90.0);
    tokio::fs::rename(&partial, &target).await?;

    let bytes = tokio::fs::metadata(&target)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let removed = prune(dir, keep).await;
    info!(
        path = %target.display(),
        bytes,
        copy_ms = copied.as_millis() as u64,
        total_ms = started
            .elapsed()
            .as_millis() as u64,
        removed,
        "database backup written"
    );
    Ok(target)
}

/// Size of the live database file in bytes (`page_count * page_size`). The
/// copy is at most this big, since `VACUUM INTO` drops free pages.
async fn database_bytes(pool: &SqlitePool) -> Result<u64> {
    let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(pool)
        .await
        .context("reading the database size")?;
    let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(pool)
        .await
        .context("reading the database size")?;
    Ok((pages.max(0) as u64).saturating_mul(page_size.max(0) as u64))
}

/// Bytes the copy needs free: the database size plus a margin.
fn required_bytes(db_bytes: u64) -> u64 {
    db_bytes.saturating_add(db_bytes / SPACE_MARGIN_DIVISOR)
}

/// Fails when `available` is known and smaller than the copy needs.
fn ensure_room(dir: &Path, db_bytes: u64, available: Option<u64>) -> Result<()> {
    let needed = required_bytes(db_bytes);
    match available {
        Some(free) if free < needed => bail!(
            "not enough free space for a database backup in {}: {} MiB free, {} MiB needed \
             (database size plus 10%); skipped",
            dir.display(),
            free / (1024 * 1024),
            needed.div_ceil(1024 * 1024)
        ),
        Some(_) => Ok(()),
        None => {
            warn!(
                "could not read the free space in {}; backing up without the check",
                dir.display()
            );
            Ok(())
        }
    }
}

/// Bytes available to this process on the volume holding `dir`.
#[cfg(unix)]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(
        dir.as_os_str()
            .as_bytes(),
    )
    .ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a valid NUL-terminated string and `stat` points to
    // writable memory for one `statvfs`, which the call fills on success.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so it initialised `stat`.
    let stat = unsafe { stat.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// Not measured on this platform; the run goes ahead without the check.
#[cfg(not(unix))]
fn free_space(_dir: &Path) -> Option<u64> {
    None
}

/// Opens the copy read-only and runs `PRAGMA quick_check` on it.
async fn check(path: &Path) -> Result<()> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .context("opening the database copy")?;
    let problems: Vec<String> = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_all(&mut conn)
        .await
        .context("checking the database copy")?;
    conn.close()
        .await
        .ok();
    if problems != ["ok"] {
        bail!(
            "database copy failed quick_check: {}",
            problems
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    Ok(())
}

/// Backups in `dir`, oldest first. Only files this task writes are listed.
fn backups(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = super::iter_dir(dir)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(PREFIX) && name.ends_with(SUFFIX)
        })
        .map(|entry| entry.path())
        .collect();
    // The names embed a fixed-width UTC timestamp, so name order is age order.
    files.sort();
    files
}

/// Deletes the oldest backups so that `keep` remain. Returns how many went.
async fn prune(dir: &Path, keep: usize) -> usize {
    let files = backups(dir);
    let excess = files
        .len()
        .saturating_sub(keep);
    let mut removed = 0;
    for file in &files[..excess] {
        match tokio::fs::remove_file(file).await {
            Ok(()) => removed += 1,
            Err(e) => warn!("failed to remove old backup {}: {e:#}", file.display()),
        }
    }
    removed
}

/// Removes copies left half-written by an interrupted run.
async fn remove_partials(dir: &Path) {
    for entry in super::iter_dir(dir) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(PREFIX) && name.ends_with(PARTIAL_SUFFIX) {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use std::sync::atomic::AtomicU64;

    fn progress() -> ProgressReporter {
        ProgressReporter::new(Arc::new(AtomicU64::new(0)))
    }

    async fn file_db(dir: &Path) -> SqlitePool {
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.join("live.db")
                .display()
        );
        let pool = crate::db::connect(&url, 1000)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO t (name) VALUES ('kept')")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = super::super::iter_dir(dir)
            .map(|e| {
                e.file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn writes_a_checked_copy_that_opens_with_the_data() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = file_db(tmp.path()).await;
        let dir = tmp
            .path()
            .join("backups");

        let path = backup(&pool, &dir, 7, Utc::now(), &progress(), free_space)
            .await
            .unwrap();

        assert_eq!(names(&dir).len(), 1, "only the finished copy is left");
        assert!(
            path.to_string_lossy()
                .ends_with(".db")
        );
        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true);
        let mut conn = SqliteConnection::connect_with(&opts)
            .await
            .unwrap();
        let name: String = sqlx::query_scalar("SELECT name FROM t WHERE id = 1")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(name, "kept");
    }

    #[tokio::test]
    async fn keeps_only_the_newest_backups_and_leaves_other_files() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = file_db(tmp.path()).await;
        let dir = tmp
            .path()
            .join("backups");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        std::fs::write(dir.join("remux-20200101T000000.000Z.db.partial"), "").unwrap();

        let start = Utc::now();
        let mut written = Vec::new();
        for i in 0..4 {
            written.push(
                backup(
                    &pool,
                    &dir,
                    2,
                    start + Duration::seconds(i),
                    &progress(),
                    free_space,
                )
                .await
                .unwrap(),
            );
        }

        let left = backups(&dir);
        assert_eq!(left, written[2..].to_vec(), "the two newest remain");
        assert!(
            dir.join("notes.txt")
                .exists()
        );
        assert!(
            names(&dir)
                .iter()
                .all(|n| !n.ends_with(".partial"))
        );
    }

    #[tokio::test]
    async fn registered_off_by_default() {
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
            .get("backupdatabase")
            .expect("task is registered");
        assert!(
            !view
                .task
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
            triggers
                .iter()
                .all(|t| !t
                    .task_id
                    .eq_ignore_ascii_case("backupdatabase")),
            "no schedule unless an admin adds one"
        );
    }

    #[tokio::test]
    async fn skips_without_writing_when_the_copy_would_not_fit() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = file_db(tmp.path()).await;
        let dir = tmp
            .path()
            .join("backups");

        let err = backup(&pool, &dir, 3, Utc::now(), &progress(), |_| Some(0))
            .await
            .unwrap_err();

        assert!(
            format!("{err:#}").contains("not enough free space"),
            "{err:#}"
        );
        assert!(names(&dir).is_empty(), "nothing is written");
    }

    #[test]
    fn needs_the_database_size_plus_a_margin() {
        let dir = Path::new("/b");
        let db = 1_000_000_000;
        assert_eq!(required_bytes(db), 1_100_000_000);
        assert!(ensure_room(dir, db, Some(1_100_000_000)).is_ok());
        assert!(ensure_room(dir, db, Some(1_099_999_999)).is_err());
        assert!(
            ensure_room(dir, db, None).is_ok(),
            "unknown space is not a failure"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reads_the_free_space_of_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(free_space(tmp.path()).is_some_and(|b| b > 0));
        assert_eq!(
            free_space(
                &tmp.path()
                    .join("missing")
            ),
            None
        );
    }

    #[test]
    fn keeps_three_by_default() {
        assert_eq!(
            remux_sdks::remux::ServerConfiguration::default().database_backup_keep,
            Some(DEFAULT_KEEP)
        );
        assert_eq!(DEFAULT_KEEP, 3);
    }

    #[test]
    fn defaults_to_the_data_dir() {
        let data = Path::new("/data");
        assert_eq!(backup_dir(None, data), data.join("backups"));
        assert_eq!(backup_dir(Some("  "), data), data.join("backups"));
        assert_eq!(
            backup_dir(Some("/mnt/backups"), data),
            PathBuf::from("/mnt/backups")
        );
    }
}
