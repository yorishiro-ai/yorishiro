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
        println!("{}", serde_json::json!({"deleted": deleted}));
        Ok(())
    }
}
