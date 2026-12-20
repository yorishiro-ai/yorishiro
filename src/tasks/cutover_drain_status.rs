use std::time::Duration;

use loco_rs::prelude::*;
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::YorishiroError;
use crate::models::system_maintenance::drain;

pub(crate) struct CutoverDrainStatus;

#[async_trait]
impl Task for CutoverDrainStatus {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "cutover_drain_status".into(),
            detail:
                "Reports remaining application work during full_lock maintenance [timeout_seconds:<secs>]"
                    .into(),
        }
    }

    async fn run(&self, ctx: &AppContext, vars: &task::Vars) -> Result<()> {
        let timeout_seconds = vars.cli_arg("timeout_seconds").unwrap_or("0");
        let timeout =
            timeout_seconds
                .parse::<u32>()
                .map_err(|_| YorishiroError::ValidationFailed {
                    message: "timeout_seconds is not an unsigned integer".into(),
                    details: vec![],
                    hint: "use 0 for a single check".into(),
                })?;
        let timeout = Duration::from_secs(u64::from(timeout));
        let deadline = Instant::now() + timeout;

        loop {
            let work = if timeout.is_zero() {
                drain::outstanding(&ctx.db).await?
            } else {
                timeout_at(deadline, drain::outstanding(&ctx.db))
                    .await
                    .map_err(|_| work_remains())??
            };
            println!("{}", serde_json::to_string(&work)?);
            if work.is_empty() {
                return Ok(());
            }
            if timeout.is_zero() || Instant::now() >= deadline {
                return Err(work_remains().into());
            }
            sleep_until((Instant::now() + POLL_INTERVAL).min(deadline)).await;
        }
    }
}

/// How often the drain status is re-read while waiting.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

fn work_remains() -> YorishiroError {
    YorishiroError::Conflict {
        message: "application drain not confirmed; keep the source workers and queue available"
            .into(),
    }
}
