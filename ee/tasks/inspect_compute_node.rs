use loco_rs::prelude::*;

use crate::edition::ee::dtos::compute::NodeAvailability;
use crate::edition::ee::models::compute_chunks::inspect_node;

pub(crate) struct InspectComputeNode;

#[async_trait]
impl Task for InspectComputeNode {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "inspect_compute_node".into(),
            detail: "Shows a compute node's lease and slots: node_id:<uuid>".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        println!("{}", report(ctx, vars).await?);
        Ok(())
    }
}

/// The JSON the task prints.
///
/// # Errors
///
/// Refuses without an active licence, and fails on a bad or unknown `node_id`.
pub async fn report(ctx: &AppContext, vars: &task::Vars) -> Result<String> {
    crate::edition::ee::controllers::middleware::edition::require_active(ctx)
        .map_err(Error::wrap)?;
    let node_id = crate::tasks::uuid_arg(vars, "node_id")?;
    let stats = inspect_node(&ctx.db, node_id, chrono::Utc::now().fixed_offset()).await?;
    let report = NodeAvailability {
        model: stats.node.model_version.clone(),
        capacity: stats.node.capacity,
        occupied: stats.occupied,
        available: stats.available,
        state: stats.node.into(),
    };
    Ok(serde_json::to_string_pretty(&report)?)
}
