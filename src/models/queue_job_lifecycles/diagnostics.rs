//! Redacted diagnostics for one accepted queue job.

use std::sync::Arc;
use std::time::Duration;

use loco_rs::app::AppContext;
use sea_orm::QuerySelect;
use sea_orm::entity::prelude::*;
use serde::Serialize;

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::_entities::queue_job_dispatch_outbox as dispatch;
use crate::workers::queue::QueuePolicy;
use crate::workers::target::WorkerTarget;

use super::{LifecycleStatus, Model, in_flight};

#[derive(Serialize)]
pub(crate) struct JobDiagnostics {
    job_id: Uuid,
    job_name: String,
    worker_class: String,
    plan: Option<String>,
    state: LifecycleStatus,
    attempt: i32,
    enqueue_at: DateTimeWithTimeZone,
    first_admitted_at: Option<DateTimeWithTimeZone>,
    claim_at: Option<DateTimeWithTimeZone>,
    start_at: Option<DateTimeWithTimeZone>,
    retry_at: Option<DateTimeWithTimeZone>,
    completed_at: Option<DateTimeWithTimeZone>,
    failed_at: Option<DateTimeWithTimeZone>,
    cancelled_at: Option<DateTimeWithTimeZone>,
    queue_start_ms: Option<i64>,
    start_objective_seconds: Option<u32>,
    start_objective: &'static str,
    queue_provider: &'static str,
    dispatch_target: Option<String>,
    published_at: Option<DateTimeWithTimeZone>,
    target_declared: Option<bool>,
    worker_availability: &'static str,
    active_leases: Option<u64>,
    concurrency_limit: Option<i32>,
    capacity: &'static str,
}

pub(crate) async fn inspect(ctx: &AppContext, id: Uuid) -> Result<JobDiagnostics, YorishiroError> {
    let job = super::Entity::find_by_id(id)
        .one(&ctx.db)
        .await
        .internal()?
        .or_not_found("queue job not found")?;
    let state = LifecycleStatus::from_row(&job.status).internal()?;
    let now = crate::data::time::now().fixed_offset();
    let (dispatch_target, published_at) = dispatch::Entity::find_by_id(id)
        .select_only()
        .columns([dispatch::Column::QueueName, dispatch::Column::PublishedAt])
        .into_tuple::<(Option<String>, Option<DateTimeWithTimeZone>)>()
        .one(&ctx.db)
        .await
        .internal()?
        .unwrap_or_default();
    let settings = crate::data::settings::configured(ctx).internal()?;
    let target_declared = dispatch_target
        .as_ref()
        .and_then(|tag| {
            WorkerTarget::parse_tag(tag)
                .or_else(|_| WorkerTarget::parse_job_tag(tag))
                .ok()
        })
        .map(|target| settings.worker_targets.contains(&target.tag()));
    let active_leases = match (&job.concurrency_key, job.concurrency_limit) {
        (Some(key), Some(_)) => {
            let others = in_flight(&ctx.db, key, now, id).await.internal()?;
            let own = state == LifecycleStatus::Running
                && super::running_lease_is_live(job.lease_until, now);
            Some(others + u64::from(own))
        }
        _ => None,
    };
    let capacity = match (active_leases, job.concurrency_limit) {
        (Some(count), Some(limit)) if count >= u64::try_from(limit).unwrap_or(0) => "saturated",
        (Some(_), Some(_)) => "below_recorded_limit",
        _ => "unknown",
    };
    let queue_provider = provider_status(ctx, settings.dispatch.enqueue_timeout_ms).await;
    let (start_objective_seconds, queue_start_ms, start_objective) =
        start_observation(ctx, &job, state, now);
    let worker_availability = match (state, job.lease_until) {
        (LifecycleStatus::Running, Some(until)) if until > now => "lease_active",
        (LifecycleStatus::Running, Some(_)) => "lease_expired",
        _ => "unknown",
    };
    Ok(JobDiagnostics {
        job_id: id,
        job_name: job.job_name,
        worker_class: job.worker_class,
        plan: job.plan,
        state,
        attempt: job.attempt,
        enqueue_at: job.enqueue_at,
        first_admitted_at: job.first_admitted_at,
        claim_at: job.claim_at,
        start_at: job.start_at,
        retry_at: job.retry_at,
        completed_at: job.completed_at,
        failed_at: job.failed_at,
        cancelled_at: job.cancelled_at,
        queue_start_ms,
        start_objective_seconds,
        start_objective,
        queue_provider,
        dispatch_target,
        published_at,
        target_declared,
        worker_availability,
        active_leases,
        concurrency_limit: job.concurrency_limit,
        capacity,
    })
}

async fn provider_status(ctx: &AppContext, timeout_ms: u64) -> &'static str {
    match &ctx.queue_provider {
        None => "not_configured",
        Some(queue) => {
            match tokio::time::timeout(Duration::from_millis(timeout_ms), queue.ping()).await {
                Ok(Ok(())) => "reachable",
                _ => "unavailable",
            }
        }
    }
}

fn start_observation(
    ctx: &AppContext,
    job: &Model,
    state: LifecycleStatus,
    now: DateTimeWithTimeZone,
) -> (Option<u32>, Option<i64>, &'static str) {
    let start_objective_seconds = job.plan.as_deref().and_then(|plan| {
        ctx.shared_store
            .get::<Arc<dyn QueuePolicy>>()?
            .start_objective_seconds(plan)
    });
    let latency = job
        .first_admitted_at
        .filter(|first| *first >= job.enqueue_at)
        .map(|first| first.signed_duration_since(job.enqueue_at));
    let start_objective = match (start_objective_seconds, latency) {
        (None, _) => "not_applicable",
        (Some(seconds), Some(elapsed))
            if elapsed <= chrono::TimeDelta::seconds(i64::from(seconds)) =>
        {
            "met"
        }
        (Some(_), Some(_)) => "missed",
        (Some(seconds), None)
            if job.admitted_at.is_none()
                && matches!(state, LifecycleStatus::Queued | LifecycleStatus::Retrying)
                && now.signed_duration_since(job.enqueue_at)
                    > chrono::TimeDelta::seconds(i64::from(seconds)) =>
        {
            "overdue"
        }
        (Some(_), None) => "unobserved",
    };
    (
        start_objective_seconds,
        latency.map(|elapsed| elapsed.num_milliseconds()),
        start_objective,
    )
}
