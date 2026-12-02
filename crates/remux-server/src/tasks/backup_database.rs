//! Writes a consistent copy of the database to a backup directory while the
//! server keeps running, checks the copy, and keeps the newest few.
//!
//! The copy is made with `VACUUM INTO`, which reads the database inside one
//! read transaction: in WAL mode writers carry on, and the copy is a
//! snapshot of a single moment (a plain file copy of a WAL database is not).
//! The copy is written as `<name>.partial`, opened read-only and checked with
//! `PRAGMA quick_check`, and only then renamed to `<name>`, so a file named
//! `remux-*.db` in the backup directory is always a complete, checked copy.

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
const DEFAULT_KEEP: i32 = 7;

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

        backup(&ctx.db, &dir, keep, Utc::now(), &progress).await?;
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
/// backups beyond `keep`. Returns the path of the new backup.
async fn backup(
    pool: &SqlitePool,
    dir: &Path,
    keep: usize,
    now: DateTime<Utc>,
    progress: &ProgressReporter,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("creating backup directory {}", dir.display()))?;
    remove_partials(dir).await;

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

        let path = backup(&pool, &dir, 7, Utc::now(), &progress())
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
                backup(&pool, &dir, 2, start + Duration::seconds(i), &progress())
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
