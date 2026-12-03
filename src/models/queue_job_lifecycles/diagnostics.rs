//! Redacted diagnostics for one accepted queue job.

use std::sync::Arc;
use std::time::Duration;

use loco_rs::app::AppContext;
use sea_orm::entity::prelude::*;
use sea_orm::{FromQueryResult, JoinType, QueryOrder, QuerySelect};
use serde::Serialize;

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::_entities::queue_job_dispatch_outbox as dispatch;
use crate::models::queue_worker_polls;
use crate::workers::queue::QueuePolicy;
use crate::workers::target::WorkerTarget;

use super::{Column, Entity, LifecycleStatus, Model, in_flight};

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum StartObjective {
    NotApplicable,
    Met,
    Missed,
    Overdue,
    Unobserved,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ProviderStatus {
    NotConfigured,
    Reachable,
    Unavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum WorkerAvailability {
    LeaseActive,
    LeaseExpired,
    Unknown,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum DispatchState {
    NoRecord,
    Unconfirmed,
    Claimed,
    Published,
}

#[derive(FromQueryResult)]
struct DispatchObservation {
    queue_name: Option<String>,
    published_at: Option<DateTimeWithTimeZone>,
    claim_until: Option<DateTimeWithTimeZone>,
}

impl DispatchObservation {
    async fn find(db: &impl ConnectionTrait, id: Uuid) -> Result<Option<Self>, DbErr> {
        dispatch::Entity::find_by_id(id)
            .select_only()
            .columns([
                dispatch::Column::QueueName,
                dispatch::Column::PublishedAt,
                dispatch::Column::ClaimUntil,
            ])
            .into_model::<Self>()
            .one(db)
            .await
    }

    fn state(&self, now: DateTimeWithTimeZone) -> DispatchState {
        if self.published_at.is_some() {
            DispatchState::Published
        } else if self.claim_until.is_some_and(|until| until > now) {
            DispatchState::Claimed
        } else {
            // A timed-out publish can reach the provider without a durable acknowledgement.
            DispatchState::Unconfirmed
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Capacity {
    Saturated,
    BelowRecordedLimit,
    Unknown,
}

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
    start_objective: StartObjective,
    queue_provider: ProviderStatus,
    dispatch_target: Option<String>,
    dispatch_state: DispatchState,
    published_at: Option<DateTimeWithTimeZone>,
    target_declared: Option<bool>,
    worker_availability: WorkerAvailability,
    worker_lease_until: Option<DateTimeWithTimeZone>,
    target_worker_availability: WorkerAvailability,
    target_worker_lease_until: Option<DateTimeWithTimeZone>,
    target_poll_status: queue_worker_polls::PollStatus,
    target_last_poll_at: Option<DateTimeWithTimeZone>,
    active_leases: Option<u64>,
    concurrency_limit: Option<i32>,
    capacity: Capacity,
}

pub(crate) async fn inspect(ctx: &AppContext, id: Uuid) -> Result<JobDiagnostics, YorishiroError> {
    let job = Entity::find_by_id(id)
        .one(&ctx.db)
        .await
        .internal()?
        .or_not_found("queue job not found")?;
    let state = LifecycleStatus::from_row(&job.status).internal()?;
    let now = crate::data::time::now().fixed_offset();
    let (dispatch_state, dispatch_target, published_at) =
        match DispatchObservation::find(&ctx.db, id).await.internal()? {
            Some(row) => (row.state(now), row.queue_name, row.published_at),
            None => (DispatchState::NoRecord, None, None),
        };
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
        (Some(count), Some(limit)) if count >= u64::try_from(limit).unwrap_or(0) => {
            Capacity::Saturated
        }
        (Some(_), Some(_)) => Capacity::BelowRecordedLimit,
        _ => Capacity::Unknown,
    };
    let queue_provider = provider_status(ctx, settings.dispatch.enqueue_timeout()).await;
    let (start_objective_seconds, queue_start_ms, start_objective) =
        start_observation(ctx, &job, state, now);
    // The lease describes this attempt only. It cannot tell whether another worker serves the target.
    let worker_lease_until = job
        .lease_until
        .filter(|_| state == LifecycleStatus::Running);
    let worker_availability = match worker_lease_until {
        Some(until) if until > now => WorkerAvailability::LeaseActive,
        Some(_) => WorkerAvailability::LeaseExpired,
        _ => WorkerAvailability::Unknown,
    };
    let target_worker_lease_until = match &dispatch_target {
        Some(tag) => target_lease_until(&ctx.db, tag, now).await.internal()?,
        None => None,
    };
    let target_worker_availability = target_worker_lease_until
        .map_or(WorkerAvailability::Unknown, |_| {
            WorkerAvailability::LeaseActive
        });
    let (target_poll_status, target_last_poll_at) =
        queue_worker_polls::observe(ctx, dispatch_target.as_deref(), now)
            .await
            .internal()?;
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
        dispatch_state,
        published_at,
        target_declared,
        worker_availability,
        worker_lease_until,
        target_worker_availability,
        target_worker_lease_until,
        target_poll_status,
        target_last_poll_at,
        active_leases,
        concurrency_limit: job.concurrency_limit,
        capacity,
    })
}

// A live attempt is evidence for its exact consumer tag, including the role prefix.
// No matching lease means there is no evidence. An idle worker can still serve the target.
async fn target_lease_until(
    db: &impl ConnectionTrait,
    tag: &str,
    now: DateTimeWithTimeZone,
) -> Result<Option<DateTimeWithTimeZone>, DbErr> {
    dispatch::Entity::find()
        .join(
            JoinType::InnerJoin,
            dispatch::Entity::belongs_to(Entity)
                .from(dispatch::Column::LifecycleId)
                .to(Column::Id)
                .into(),
        )
        .filter(dispatch::Column::QueueName.eq(tag))
        .filter(dispatch::Column::PublishedAt.is_not_null())
        .filter(Column::Status.eq(LifecycleStatus::Running.as_db_str()))
        .filter(Column::LeaseUntil.gt(now))
        .order_by_desc(Column::LeaseUntil)
        .select_only()
        .column(Column::LeaseUntil)
        .into_tuple()
        .one(db)
        .await
}

async fn provider_status(ctx: &AppContext, timeout: Duration) -> ProviderStatus {
    match &ctx.queue_provider {
        None => ProviderStatus::NotConfigured,
        Some(queue) => match tokio::time::timeout(timeout, queue.ping()).await {
            Ok(Ok(())) => ProviderStatus::Reachable,
            _ => ProviderStatus::Unavailable,
        },
    }
}

fn start_observation(
    ctx: &AppContext,
    job: &Model,
    state: LifecycleStatus,
    now: DateTimeWithTimeZone,
) -> (Option<u32>, Option<i64>, StartObjective) {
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
        (None, _) => StartObjective::NotApplicable,
        (Some(seconds), Some(elapsed))
            if elapsed <= chrono::TimeDelta::seconds(i64::from(seconds)) =>
        {
            StartObjective::Met
        }
        (Some(_), Some(_)) => StartObjective::Missed,
        (Some(seconds), None)
            if job.admitted_at.is_none()
                && matches!(state, LifecycleStatus::Queued | LifecycleStatus::Retrying)
                && now.signed_duration_since(job.enqueue_at)
                    > chrono::TimeDelta::seconds(i64::from(seconds)) =>
        {
            StartObjective::Overdue
        }
        (Some(_), None) => StartObjective::Unobserved,
    };
    (
        start_objective_seconds,
        latency.map(|elapsed| elapsed.num_milliseconds()),
        start_objective,
    )
}
