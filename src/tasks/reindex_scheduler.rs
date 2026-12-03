//! Schedules automatic reindexing across the deployment.

use loco_rs::prelude::*;
use loco_rs::task::Vars;

pub struct ReindexScheduler;

#[async_trait]
impl Task for ReindexScheduler {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "reindex_scheduler".into(),
            detail: "Enqueue needed embedding reindexes across the deployment".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, _vars: &Vars) -> Result<()> {
        crate::workers::startup_reindex::run_metadata_scan(ctx).await
    }
}
