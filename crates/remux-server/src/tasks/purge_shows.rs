use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::AppContext;

pub struct PurgeShowsTask;

#[async_trait]
impl Task for PurgeShowsTask {
    fn key(&self) -> &str {
        "PurgeShows"
    }
    fn name(&self) -> &str {
        "Purge Shows"
    }
    fn description(&self) -> &str {
        "Wipes all TV shows, seasons, and episodes from the database."
    }
    fn short_description(&self) -> &str {
        "Removes all show items (no physical files are deleted)."
    }
    fn category(&self) -> TaskCategory {
        TaskCategory::Purge
    }
    fn destructive(&self) -> bool {
        true
    }

    async fn run(
        &self,
        ctx: AppContext,
        _tasks: Arc<TaskService>,
        _progress: ProgressReporter,
    ) -> Result<LibraryChange> {
        super::purge_shared::purge_by_kinds(&ctx, &["series", "season", "episode"])
            .await?;
        Ok(LibraryChange::Changed)
    }
}
