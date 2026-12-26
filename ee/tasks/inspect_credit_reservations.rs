use loco_rs::prelude::*;

use crate::YorishiroError;
use crate::edition::ee::models::compute_credit_ledger::open_reservations;
use crate::models::pagination::ListParams;

pub(crate) struct InspectCreditReservations;

#[async_trait]
impl Task for InspectCreditReservations {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "inspect_credit_reservations".into(),
            detail: "Lists unsettled compute credits: workspace_id:<uuid> [offset:<rows>]".into(),
        }
    }

    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        crate::edition::ee::controllers::middleware::edition::require_active(ctx)
            .map_err(Error::wrap)?;
        let workspace_id = crate::tasks::uuid_arg(vars, "workspace_id")?;
        let offset = vars
            .cli_arg("offset")
            .unwrap_or("0")
            .parse::<i64>()
            .map_err(|_| {
                YorishiroError::invalid_input(
                    "offset is not an integer",
                    "provide the number of reservations to skip",
                )
            })?;
        let reservations =
            open_reservations(&ctx.db, workspace_id, ListParams::new(None, Some(offset))).await?;
        println!("{}", serde_json::to_string_pretty(&reservations)?);
        Ok(())
    }
}
