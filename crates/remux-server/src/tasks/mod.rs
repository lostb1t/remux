use anyhow::{Result, anyhow};
use async_trait::async_trait;
use chrono::Utc;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::{sync::Mutex as AsyncMutex, task::JoinHandle};
use tokio_cron_scheduler::{Job, JobScheduler, job::JobId};
use tracing::{error, info};

use crate::{AppContext, db};
use remux_sdks::remux::TaskTriggerInfoType;
use strum_macros::{Display, EnumString};

mod backup_database;
pub(crate) mod catalog_import_shared;
mod clean_cache_directory;
mod clean_transcode_folder;
mod clear_cache;
mod import_media_trackers;
mod jellyfin_import;
mod orphan_images;
mod purge_iptv;
mod purge_media;
mod purge_metrics;
mod purge_movies;
mod purge_music;
mod purge_shared;
mod purge_shows;
mod refresh_all_meta;
mod refresh_changed_images;
mod refresh_iptv;
mod refresh_library;
mod refresh_popularity;
pub use crate::common::ProgressReporter;
use backup_database::BackupDatabaseTask;
use clean_cache_directory::CleanCacheDirectoryTask;
use clean_transcode_folder::CleanTranscodeFolderTask;
use clear_cache::ClearCacheTask;
use import_media_trackers::ImportMediaTrackersTask;
use jellyfin_import::JellyfinImportTask;
use purge_iptv::PurgeIptvTask;
use purge_media::PurgeMediaTask;
use purge_metrics::PurgeMetricsTask;
use purge_movies::PurgeMoviesTask;
use purge_music::PurgeMusicTask;
use purge_shows::PurgeShowsTask;
pub(crate) use refresh_all_meta::RefreshAllMetaTask;
use refresh_changed_images::RefreshChangedImagesTask;
use refresh_iptv::RefreshIptvTask;
use refresh_library::{
    RefreshCatalogsTask, RefreshIndexesTask, RefreshLibraryTask, RefreshMetadataTask,
};
use refresh_popularity::RefreshPopularityTask;

// --- Task category ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Display, EnumString)]
pub enum TaskCategory {
    Library,
    #[strum(to_string = "Live TV")]
    LiveTv,
    Users,
    Maintenance,
    Purge,
}

impl TaskCategory {
    pub fn rank(self) -> usize {
        match self {
            Self::Library => 0,
            Self::LiveTv => 1,
            Self::Users => 2,
            Self::Maintenance => 3,
            Self::Purge => 4,
        }
    }
}

// --- Task status ---

#[derive(Debug, Clone, PartialEq)]
pub enum TaskStatus {
    Idle,
    Running,
    Stopped,
    Failed(String),
}

// --- Library change ---

/// Whether a finished task changed anything clients show from the library.
///
/// The runner tells every connected client to refetch (`LibraryChanged`) only
/// for `Changed`, so a task that cannot tell must return `Changed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryChange {
    Changed,
    Unchanged,
}

impl LibraryChange {
    pub fn is_changed(self) -> bool {
        self == Self::Changed
    }
}

impl From<bool> for LibraryChange {
    fn from(changed: bool) -> Self {
        if changed {
            Self::Changed
        } else {
            Self::Unchanged
        }
    }
}

impl std::ops::BitOr for LibraryChange {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        (self.is_changed() || rhs.is_changed()).into()
    }
}

impl std::ops::BitOrAssign for LibraryChange {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = *self | rhs;
    }
}

// --- Task trait ---

#[async_trait]
pub trait Task: Send + Sync + 'static {
    fn key(&self) -> &str;
    fn name(&self) -> &str;
    fn description(&self) -> &str {
        ""
    }
    fn short_description(&self) -> &str {
        ""
    }
    fn category(&self) -> TaskCategory {
        TaskCategory::Maintenance
    }
    fn destructive(&self) -> bool {
        false
    }

    async fn run(
        &self,
        ctx: AppContext,
        tasks: Arc<TaskService>,
        progress: ProgressReporter,
    ) -> Result<LibraryChange>;
}

// --- TaskView (read-only snapshot for API consumers) ---

pub struct TaskView {
    pub task: Arc<dyn Task>,
    pub status: TaskStatus,
    pub progress: f64,
}

// --- TaskHandler ---

pub struct TaskHandler {
    task: Arc<dyn Task>,
    jobs: Vec<JobId>,
    status: Arc<Mutex<TaskStatus>>,
    progress: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl TaskHandler {
    fn new(task: Arc<dyn Task>) -> Self {
        Self {
            task,
            jobs: Vec::new(),
            status: Arc::new(Mutex::new(TaskStatus::Idle)),
            progress: Arc::new(AtomicU64::new(0)),
            handle: None,
        }
    }

    pub fn key(&self) -> &str {
        self.task
            .key()
    }

    fn lock_status(&self) -> std::sync::MutexGuard<'_, TaskStatus> {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.handle
            .as_ref()
            .map(|h| !h.is_finished())
            .unwrap_or(false)
    }

    pub fn view(&self) -> TaskView {
        TaskView {
            task: self
                .task
                .clone(),
            status: self
                .lock_status()
                .clone(),
            progress: f64::from_bits(
                self.progress
                    .load(Ordering::Relaxed),
            ),
        }
    }

    pub fn run(&mut self, ctx: AppContext, task_service: Arc<TaskService>) {
        if self.is_running() {
            return;
        }

        self.progress
            .store(0u64, Ordering::Relaxed);
        *self.lock_status() = TaskStatus::Running;

        let task = self
            .task
            .clone();
        let task_key = task
            .key()
            .to_string();
        let status = self
            .status
            .clone();
        let progress = ProgressReporter::new(
            self.progress
                .clone(),
        );

        let handle = tokio::spawn(async move {
            let start_at = Utc::now().naive_utc();
            let instant = Instant::now();
            info!(task = %task.name(), "starting");

            let result = task
                .run(ctx.clone(), task_service, progress)
                .await;
            let elapsed = instant.elapsed();

            // Flush WAL after every task so write bursts don't accumulate into
            // a large WAL that degrades subsequent read performance.
            sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
                .execute(&ctx.db)
                .await
                .ok();

            // Update query-planner statistics so bulk-write tasks don't leave
            // stale sqlite_stat1 rows that cause full-table scans on reads.
            sqlx::query("PRAGMA optimize")
                .execute(&ctx.db)
                .await
                .ok();

            let (new_status, db_status) = match &result {
                Ok(change) => {
                    info!(task = %task.name(), elapsed = ?elapsed, ?change, "completed");
                    if change.is_changed() {
                        ctx.signals
                            .emit(crate::signals::Event::LibraryChanged);
                    }
                    (TaskStatus::Idle, db::TaskResultStatus::Completed)
                }
                Err(e) => {
                    error!(task = %task_key, error = %e, "failed");
                    (
                        TaskStatus::Failed(e.to_string()),
                        db::TaskResultStatus::Failed,
                    )
                }
            };

            *status
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = new_status;

            let end_at = Utc::now().naive_utc();
            ctx.signals
                .emit(crate::signals::Event::TaskCompleted(
                    crate::signals::TaskCompletedInfo {
                        task_key: task_key.clone(),
                        task_name: task
                            .name()
                            .to_string(),
                        category: task
                            .category()
                            .to_string(),
                        status: db_status.clone(),
                        start_at,
                        end_at,
                        error: result
                            .as_ref()
                            .err()
                            .map(|e| format!("{e:#}")),
                    },
                ));

            let task_result = db::TaskResult {
                task_id: task_key.clone(),
                start_at,
                end_at,
                status: db_status,
            };

            if let Err(e) = task_result
                .save(&ctx.db)
                .await
            {
                error!(task = %task_key, error = %e, "failed to save result");
            }
        });

        self.handle = Some(handle);
    }

    pub fn stop(&mut self) {
        if let Some(handle) = self
            .handle
            .take()
        {
            handle.abort();
            *self.lock_status() = TaskStatus::Stopped;
            info!(task = %self.task.key(), "stopped");
        }
    }
}

// --- TaskService ---

#[derive(Clone)]
pub struct TaskService {
    scheduler: JobScheduler,
    tasks: Arc<AsyncMutex<HashMap<String, TaskHandler>>>,
    ctx: AppContext,
}

impl TaskService {
    pub async fn new(ctx: AppContext) -> Result<Self> {
        let scheduler = JobScheduler::new().await?;
        let tasks = Arc::new(AsyncMutex::new(HashMap::new()));

        let service = Self {
            scheduler,
            tasks,
            ctx: ctx.clone(),
        };

        service
            .register_task(Arc::new(ClearCacheTask))
            .await?;
        service
            .register_task(Arc::new(BackupDatabaseTask))
            .await?;
        service
            .register_task(Arc::new(CleanTranscodeFolderTask))
            .await?;
        service
            .register_task(Arc::new(CleanCacheDirectoryTask))
            .await?;
        service
            .register_task(Arc::new(RefreshLibraryTask))
            .await?;
        service
            .register_task(Arc::new(RefreshCatalogsTask))
            .await?;
        service
            .register_task(Arc::new(RefreshIndexesTask))
            .await?;
        service
            .register_task(Arc::new(RefreshMetadataTask))
            .await?;
        service
            .register_task(Arc::new(RefreshAllMetaTask))
            .await?;
        service
            .register_task(Arc::new(PurgeMediaTask))
            .await?;
        service
            .register_task(Arc::new(PurgeIptvTask))
            .await?;
        service
            .register_task(Arc::new(PurgeMoviesTask))
            .await?;
        service
            .register_task(Arc::new(PurgeShowsTask))
            .await?;
        service
            .register_task(Arc::new(PurgeMusicTask))
            .await?;
        service
            .register_task(Arc::new(JellyfinImportTask))
            .await?;
        service
            .register_task(Arc::new(RefreshIptvTask))
            .await?;
        service
            .register_task(Arc::new(RefreshPopularityTask))
            .await?;
        service
            .register_task(Arc::new(RefreshChangedImagesTask))
            .await?;
        service
            .register_task(Arc::new(PurgeMetricsTask))
            .await?;
        service
            .register_task(Arc::new(ImportMediaTrackersTask))
            .await?;
        let triggers = db::TaskTrigger::get_all(
            &service
                .ctx
                .db,
        )
        .await?;
        for trigger in triggers {
            if let Err(e) = service
                .add_trigger(trigger.clone())
                .await
            {
                error!(
                    task_id = %trigger.task_id,
                    cron = ?trigger.cron,
                    "Failed to add trigger (skipping): {}",
                    e
                );
            }
        }

        Ok(service)
    }

    pub async fn register_task(&self, task: Arc<dyn Task>) -> Result<()> {
        let key = task
            .key()
            .to_lowercase();
        self.tasks
            .lock()
            .await
            .insert(key, TaskHandler::new(task));
        Ok(())
    }

    pub async fn add_trigger(&self, trigger: db::TaskTrigger) -> Result<()> {
        let Some(cron) = trigger.cron else {
            return Ok(());
        };
        // Normalize 5-field standard cron (MIN HOUR DOM MON DOW) to 6-field
        // (SEC MIN HOUR DOM MON DOW) expected by tokio_cron_scheduler.
        let cron = if cron
            .split_whitespace()
            .count()
            == 5
        {
            format!("0 {cron}")
        } else {
            cron
        };

        let tasks = self
            .tasks
            .clone();
        let ctx = self
            .ctx
            .clone();
        let task_service = self.clone();
        let task_id = trigger
            .task_id
            .to_lowercase();
        let task_id_for_closure = task_id.clone();

        let job = Job::new_async(cron.as_str(), move |_uuid, _l| {
            let tasks = tasks.clone();
            let ctx = ctx.clone();
            let task_service = Arc::new(task_service.clone());
            let task_id = task_id_for_closure.clone();

            Box::pin(async move {
                if let Some(handler) = tasks
                    .lock()
                    .await
                    .get_mut(&task_id)
                {
                    handler.run(ctx, task_service);
                }
            })
        })?;

        let job_id = job.guid();
        self.scheduler
            .add(job)
            .await?;

        if let Some(handler) = self
            .tasks
            .lock()
            .await
            .get_mut(&task_id)
        {
            handler
                .jobs
                .push(job_id);
        }

        Ok(())
    }

    pub async fn replace_triggers(
        &self,
        task_key: &str,
        triggers: Vec<db::TaskTrigger>,
    ) -> Result<()> {
        let key = task_key.to_lowercase();
        let mut tasks = self
            .tasks
            .lock()
            .await;
        let handler = tasks
            .get_mut(&key)
            .ok_or_else(|| anyhow!("Task not found: {task_key}"))?;

        for job_id in handler
            .jobs
            .drain(..)
        {
            let _ = self
                .scheduler
                .remove(&job_id)
                .await;
        }

        drop(tasks);

        db::TaskTrigger::delete_by_task_id(
            &self
                .ctx
                .db,
            task_key,
        )
        .await?;

        for trigger in triggers {
            trigger
                .save(
                    &self
                        .ctx
                        .db,
                )
                .await?;
            self.add_trigger(trigger)
                .await?;
        }

        Ok(())
    }

    pub async fn run_task(&self, task_key: &str) -> Result<()> {
        if let Some(handler) = self
            .tasks
            .lock()
            .await
            .get_mut(&task_key.to_lowercase())
        {
            handler.run(
                self.ctx
                    .clone(),
                Arc::new(self.clone()),
            );
        }
        Ok(())
    }

    pub async fn run_startup_tasks(&self) -> Result<()> {
        let triggers = db::TaskTrigger::get_all(
            &self
                .ctx
                .db,
        )
        .await?;
        for trigger in triggers {
            if trigger.kind == TaskTriggerInfoType::StartupTrigger {
                self.run_task(&trigger.task_id)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn stop_task(&self, task_key: &str) -> Result<()> {
        if let Some(handler) = self
            .tasks
            .lock()
            .await
            .get_mut(&task_key.to_lowercase())
        {
            handler.stop();
        }
        Ok(())
    }

    pub async fn deregister_task(&self, key: &str) -> Result<()> {
        let key = key.to_lowercase();
        let mut tasks = self
            .tasks
            .lock()
            .await;
        if let Some(mut handler) = tasks.remove(&key) {
            handler.stop();
            for job_id in &handler.jobs {
                let _ = self
                    .scheduler
                    .remove(job_id)
                    .await;
            }
        }
        Ok(())
    }

    pub async fn start(&self) -> Result<()> {
        self.scheduler
            .start()
            .await?;
        Ok(())
    }

    pub async fn get_task_handlers(&self) -> HashMap<String, TaskView> {
        self.tasks
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), v.view()))
            .collect()
    }
}

pub(super) fn iter_dir(
    path: impl AsRef<std::path::Path>,
) -> impl Iterator<Item = std::fs::DirEntry> {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registry_lists_phase_tasks_without_default_triggers() {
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

        for (key, name) in [
            ("refreshlibrary", "Refresh Library"),
            ("refreshcatalogs", "Refresh Catalogs"),
            ("refreshindexes", "Refresh File Indexes"),
            ("refreshmetadata", "Refresh Metadata"),
        ] {
            let view = handlers
                .get(key)
                .unwrap_or_else(|| panic!("{key} is not registered"));
            assert_eq!(
                view.task
                    .name(),
                name
            );
            assert_eq!(
                view.task
                    .category(),
                TaskCategory::Library
            );
            assert!(
                !view
                    .task
                    .destructive()
            );
        }

        // The new tasks must not change anything for existing users: no
        // trigger rows are created for them.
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
                .all(|t| !matches!(
                    t.task_id
                        .to_lowercase()
                        .as_str(),
                    "refreshcatalogs" | "refreshindexes" | "refreshmetadata"
                ))
        );
    }

    struct FailingTask;

    #[async_trait]
    impl Task for FailingTask {
        fn key(&self) -> &str {
            "failingtask"
        }
        fn name(&self) -> &str {
            "Failing Task"
        }
        async fn run(
            &self,
            _ctx: AppContext,
            _tasks: Arc<TaskService>,
            _progress: ProgressReporter,
        ) -> Result<LibraryChange> {
            Err(anyhow::anyhow!("disk full").context("could not write cache"))
        }
    }

    /// A task that reports a fixed `LibraryChange`.
    struct FixedChangeTask(LibraryChange);

    #[async_trait]
    impl Task for FixedChangeTask {
        fn key(&self) -> &str {
            "fixedchangetask"
        }
        fn name(&self) -> &str {
            "Fixed Change Task"
        }
        async fn run(
            &self,
            _ctx: AppContext,
            _tasks: Arc<TaskService>,
            _progress: ProgressReporter,
        ) -> Result<LibraryChange> {
            Ok(self.0)
        }
    }

    /// Runs a task to completion and reports whether connected clients were
    /// sent `LibraryChanged`.
    async fn clients_told_library_changed(change: LibraryChange) -> bool {
        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        let mut clients = ctx
            .ws_tx
            .subscribe();
        let service = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        let mut handler = TaskHandler::new(Arc::new(FixedChangeTask(change)));
        handler.run(ctx, service);
        handler
            .handle
            .take()
            .unwrap()
            .await
            .unwrap();
        // The websocket subscriber forwards the event on a spawned task.
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while let Ok(Ok(event)) =
            tokio::time::timeout_at(deadline, clients.recv()).await
        {
            if matches!(event, crate::ws::WsEvent::LibraryChanged) {
                return true;
            }
        }
        false
    }

    /// A run that changed nothing (a rescan that found the same files) does
    /// not make every client refetch its library views.
    #[tokio::test]
    async fn unchanged_task_run_sends_no_library_changed() {
        assert!(!clients_told_library_changed(LibraryChange::Unchanged).await);
    }

    /// A run that added or removed something still tells clients.
    #[tokio::test]
    async fn changed_task_run_sends_library_changed() {
        assert!(clients_told_library_changed(LibraryChange::Changed).await);
    }

    /// A finished task reaches a `TaskCompleted` webhook with its status,
    /// duration and error.
    #[tokio::test]
    async fn finished_task_fires_task_completed_webhook() {
        use httpmock::{Method::POST, MockServer};
        use remux_sdks::remux::{HttpWebhookConfig, WebhookDestination, WebhookEvent};
        use sqlx::types::Json;

        let (_server, guard) = crate::integration_test::new_test_server()
            .await
            .unwrap();
        let ctx = guard
            .0
            .clone();
        let hook = MockServer::start_async().await;
        let delivered = hook
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/hook")
                    .json_body_partial(r#"{"NotificationType":"TaskCompleted"}"#)
                    .json_body_partial(r#"{"TaskId":"failingtask"}"#)
                    .json_body_partial(r#"{"TaskName":"Failing Task"}"#)
                    .json_body_partial(r#"{"TaskCategory":"Maintenance"}"#)
                    .json_body_partial(r#"{"TaskStatus":"Failed"}"#)
                    .json_body_partial(
                        r#"{"TaskMessage":"could not write cache: disk full"}"#,
                    )
                    .json_body_partial(r#"{"TaskDurationSeconds":0}"#);
                then.status(204);
            })
            .await;
        db::Webhook {
            id: uuid::Uuid::new_v4(),
            name: "tasks".into(),
            enabled: true,
            destination: Json(WebhookDestination::Http(HttpWebhookConfig {
                url: hook.url("/hook"),
                ..Default::default()
            })),
            events: Json(vec![WebhookEvent::TaskCompleted]),
            send_all_properties: true,
            ..Default::default()
        }
        .save(&ctx.db)
        .await
        .unwrap();

        let service = Arc::new(
            TaskService::new(ctx.clone())
                .await
                .unwrap(),
        );
        let mut handler = TaskHandler::new(Arc::new(FailingTask));
        handler.run(ctx, service);
        // The task and the webhook delivery both run on spawned tasks.
        for _ in 0..100 {
            if delivered
                .hits_async()
                .await
                > 0
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        delivered
            .assert_async()
            .await;
    }
}
