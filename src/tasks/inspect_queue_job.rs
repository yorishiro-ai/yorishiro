use loco_rs::prelude::*;

use crate::models::queue_job_lifecycles::diagnostics;

pub(crate) struct InspectQueueJob;

#[async_trait]
impl Task for InspectQueueJob {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "inspect_queue_job".into(),
            detail: "Shows queue timing, routing and capacity observations: job_id:<uuid>".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        let id = super::uuid_arg(vars, "job_id")?;
        let job = diagnostics::inspect(ctx, id).await?;
        println!("{}", serde_json::to_string_pretty(&job)?);
        Ok(())
    }
}
