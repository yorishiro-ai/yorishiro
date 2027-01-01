use loco_rs::prelude::*;

pub struct PurgeQueueLifecycles;

#[async_trait]
impl Task for PurgeQueueLifecycles {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "purge_queue_lifecycles".into(),
            detail: "Delete finished queue job records older than the configured retention".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, _vars: &task::Vars) -> Result<()> {
        let days = crate::data::settings::configured(ctx)?
            .limits
            .queue_retention_days;
        let deleted =
            crate::models::queue_job_lifecycles::Entity::purge_finished(&ctx.db, days).await?;
        // Redis keeps finished jobs forever; the SQL queues also apply their own shorter retention.
        if let Some(queue) = &ctx.queue_provider {
            let finished = vec![
                loco_rs::bgworker::JobStatus::Completed,
                loco_rs::bgworker::JobStatus::Failed,
                loco_rs::bgworker::JobStatus::Cancelled,
            ];
            queue
                .clear_jobs_older_than(i64::from(days), &finished)
                .await?;
        }
        println!("{}", serde_json::json!({"deleted": deleted}));
        Ok(())
    }
}
