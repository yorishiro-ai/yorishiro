use loco_rs::prelude::*;

use crate::YorishiroError;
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
        let id = vars.cli_arg("job_id")?.parse::<Uuid>().map_err(|_| {
            YorishiroError::ValidationFailed {
                message: "job_id is not a valid UUID".into(),
                details: vec![],
                hint: "provide the queue lifecycle UUID".into(),
            }
        })?;
        let job = diagnostics::inspect(ctx, id).await?;
        println!("{}", serde_json::to_string_pretty(&job)?);
        Ok(())
    }
}
