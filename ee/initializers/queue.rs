//! Worker policies and dispatch extensions installed over the base defaults.

use std::sync::Arc;

use loco_rs::{Result, app::AppContext};

use crate::edition::ee::controllers::middleware::edition;
use crate::edition::ee::{data, workers};

pub(crate) fn install(ctx: &AppContext) -> Result<()> {
    let licensed = edition::is_active(ctx);
    if let Some(limits) = unless_ignored(
        data::compute_daily_limits::DailyTokenLimits::from_config(&ctx.config),
        licensed,
    )? {
        ctx.shared_store.insert(limits);
    }
    let enabled = unless_ignored(data::plan::plan_policy_enabled(&ctx.config), licensed)?;
    ctx.shared_store
        .insert(Arc::new(data::plan::PlanPolicySetting {
            enabled: enabled.unwrap_or(false),
        }));
    if let Some(limits) = unless_ignored(
        data::worker_policy::WorkerClassLimits::from_config(&ctx.config),
        licensed,
    )? {
        ctx.shared_store.insert(Arc::new(limits));
    }
    ctx.shared_store
        .insert(Arc::new(workers::queue::PlanQueuePolicy(Arc::downgrade(
            &ctx.shared_store,
        ))) as Arc<dyn crate::workers::queue::QueuePolicy>);
    Ok(())
}

/// An invalid enterprise setting stops a licensed start only: without a licence the setting is ignored.
fn unless_ignored<T, E>(
    parsed: std::result::Result<T, E>,
    licensed: bool,
) -> std::result::Result<Option<T>, E> {
    match parsed {
        Ok(value) => Ok(Some(value)),
        Err(error) if licensed => Err(error),
        Err(_) => Ok(None),
    }
}
