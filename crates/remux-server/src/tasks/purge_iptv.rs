use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

use super::{LibraryChange, ProgressReporter, Task, TaskCategory, TaskService};
use crate::AppContext;

pub struct PurgeIptvTask;

#[async_trait]
impl Task for PurgeIptvTask {
    fn key(&self) -> &str {
        "PurgeIptv"
    }
    fn name(&self) -> &str {
        "Purge IPTV"
    }
    fn description(&self) -> &str {
        "Wipes all IPTV channels and programs from the database."
    }
    fn short_description(&self) -> &str {
        "Removes all TV channels and programs (no physical files are deleted)."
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
        super::purge_shared::purge_by_kinds(&ctx, &["tv_channel", "tv_program"])
            .await?;
        Ok(LibraryChange::Changed)
    }
}
