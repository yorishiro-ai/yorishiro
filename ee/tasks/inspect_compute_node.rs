use loco_rs::prelude::*;

use crate::YorishiroError;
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
        let node_id = vars.cli_arg("node_id")?.parse::<Uuid>().map_err(|_| {
            YorishiroError::ValidationFailed {
                message: "node_id is not a valid UUID".into(),
                details: vec![],
                hint: "provide the node returned when it was registered".into(),
            }
        })?;
        let stats = inspect_node(&ctx.db, node_id, chrono::Utc::now().fixed_offset()).await?;
        let report = NodeAvailability {
            model: stats.node.model_version.clone(),
            capacity: stats.node.capacity,
            occupied: stats.occupied,
            available: stats.available,
            state: stats.node.into(),
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        Ok(())
    }
}
