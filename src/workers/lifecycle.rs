//! The queue-lifecycle protocol every target-restricted worker follows.
//!
//! A job that carries a `lifecycle_id` is admitted against `queue_job_lifecycles` before it runs, keeps its lease alive while it runs, and is recorded as completed or deferred afterwards.
//! A job without one (enqueued before lifecycle tracking existed) just runs.

use std::future::Future;

use loco_rs::app::AppContext;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait};
use uuid::Uuid;

use crate::models::queue_job_lifecycles::{
    Admission, Entity, Heartbeat, LifecycleStatus, TrailNote,
};
use crate::workers::embedding_sync::WorkerClass;
use crate::workers::target::WorkerTarget;

const SATURATED: &str = "worker capacity saturated";

/// Waits before each retry of an admission that hit a busy database.
/// SQLite lock contention clears on its own, and a delivery that gives up leaves its lifecycle in flight.
const CLAIM_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(1),
];

pub(super) enum Start {
    Running {
        attempt: Attempt,
        heartbeat: Heartbeat,
    },
    Skip,
    Saturated {
        attempt: Option<i32>,
    },
}

impl Start {
    pub(super) async fn claim(
        db: &DatabaseConnection,
        id: Uuid,
        resources: Vec<serde_json::Value>,
    ) -> Result<Self, DbErr> {
        let mut delays = CLAIM_RETRY_DELAYS.into_iter();
        loop {
            let error = match Entity::start(db, id).await {
                Ok(admission) => return Ok(Self::from_admission(db, id, admission)),
                Err(error) => error,
            };
            let Some(delay) = delays.next().filter(|_| is_transient(&error)) else {
                // The provider marks this delivery failed and will not run it again,
                // so nothing else would ever move its lifecycle out of in-flight.
                close_failed_delivery(db, id, &error, resources).await;
                return Err(error);
            };
            tracing::warn!(
                lifecycle_id = %id,
                error = %error,
                retry_in_ms = delay.as_millis(),
                "queue admission hit a busy database; retrying"
            );
            tokio::time::sleep(delay).await;
        }
    }

    fn from_admission(db: &DatabaseConnection, id: Uuid, admission: Admission) -> Self {
        match admission {
            Admission::Started { attempt } | Admission::Recovered { attempt } => Self::Running {
                attempt: Attempt {
                    id,
                    number: attempt,
                },
                heartbeat: Entity::heartbeat(db.clone(), id, attempt),
            },
            Admission::Duplicate { .. } | Admission::NotDue | Admission::Terminal => Self::Skip,
            Admission::Saturated { attempt } => Self::Saturated { attempt },
        }
    }
}

/// Whether a failed admission is worth retrying: the database was busy, not the request invalid.
fn is_transient(error: &DbErr) -> bool {
    let message = error.to_string().to_lowercase();
    [
        "database is locked",
        "database table is locked",
        "sqlite_busy",
        "deadlock",
        "could not serialize",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

async fn close_failed_delivery(
    db: &DatabaseConnection,
    id: Uuid,
    error: &DbErr,
    resources: Vec<serde_json::Value>,
) {
    let diagnostic = format!("delivery failed before admission: {error}");
    if let Err(note) = Entity::fail_unadmitted(db, id, &diagnostic, resources).await {
        tracing::warn!(
            lifecycle_id = %id,
            error = %note,
            "could not close a delivery that failed before admission"
        );
    }
}

pub(super) struct Attempt {
    id: Uuid,
    number: i32,
}

impl Attempt {
    // The worker can finish on its own transaction to commit related writes with the outcome.
    pub(super) async fn finish(
        &self,
        conn: &impl ConnectionTrait,
        status: LifecycleStatus,
        diagnostic: Option<&str>,
        note: TrailNote,
    ) -> Result<(), DbErr> {
        Entity::finish_with_trail(conn, self.id, Some(self.number), status, diagnostic, note).await
    }
}

/// Failed attempts remain eligible for Loco's explicit failed-job retry.
pub(crate) async fn perform_with_terminal_lifecycle<F, Fut>(
    ctx: &AppContext,
    lifecycle_id: Option<Uuid>,
    class: WorkerClass,
    workspace_id: Uuid,
    worker_name: String,
    work: F,
) -> loco_rs::Result<()>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = loco_rs::Result<()>>,
{
    perform_with_lifecycle(
        ctx,
        lifecycle_id,
        class,
        workspace_id,
        worker_name,
        || async { work().await.map(|()| WorkStatus::COMPLETE) },
    )
    .await
}

pub(crate) struct WorkStatus {
    pub retry_after: Option<std::time::Duration>,
}

impl WorkStatus {
    pub(crate) const COMPLETE: Self = Self { retry_after: None };
}

pub(crate) async fn perform_with_lifecycle<F, Fut>(
    ctx: &AppContext,
    lifecycle_id: Option<Uuid>,
    class: WorkerClass,
    workspace_id: Uuid,
    worker_name: String,
    work: F,
) -> loco_rs::Result<()>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = loco_rs::Result<WorkStatus>>,
{
    let Some(id) = lifecycle_id else {
        return work().await.map(|_| ());
    };
    let job = Entity::find_by_id(id)
        .one(&ctx.db)
        .await
        .map_err(|error| message(&error))?
        .ok_or_else(|| loco_rs::Error::Message("the job row is missing".into()))?;
    let (attempt, heartbeat) = match Start::claim(&ctx.db, id, Vec::new())
        .await
        .map_err(|error| message(&error))?
    {
        Start::Running { attempt, heartbeat } => (attempt, heartbeat),
        Start::Skip => return Ok(()),
        Start::Saturated { attempt } => {
            return defer_and_requeue(ctx, id, attempt, class, workspace_id, &worker_name).await;
        }
    };
    // Every log line of the attempt carries the job's identifiers.
    let span = tracing::info_span!(
        "job",
        lifecycle_id = %id,
        attempt = attempt.number,
        workspace_id = %workspace_id,
        worker_class = class.as_db_str(),
    );
    let work = tracing::Instrument::instrument(work(), span);
    let request_id = job.request_id.unwrap_or_else(|| id.to_string());
    let (result, resources) = crate::controllers::middleware::access_log::within_request(
        request_id,
        job.invoked_by,
        work,
    )
    .await;
    heartbeat.abort();
    match result {
        Ok(WorkStatus {
            retry_after: Some(delay),
        }) => {
            // Join the heartbeat before returning the attempt to the queue.
            let _ = heartbeat.await;
            let deferred = release_for_retry(
                ctx,
                id,
                attempt.number,
                class,
                workspace_id,
                &worker_name,
                delay,
            )
            .await;
            if let Err(error) = &deferred {
                // The relay republishes only queued or retrying jobs, so a row left running would wait for a lease nobody collects.
                if let Err(note) = attempt
                    .finish(
                        &ctx.db,
                        LifecycleStatus::Failed,
                        Some(&error.to_string()),
                        TrailNote {
                            resources,
                            error: Some(crate::error::describe_loco(error)),
                        },
                    )
                    .await
                {
                    tracing::warn!(lifecycle_id = %id, error = %note, "could not close a job whose deferral failed");
                }
            }
            deferred
        }
        Ok(WorkStatus { retry_after: None }) => attempt
            .finish(
                &ctx.db,
                LifecycleStatus::Completed,
                None,
                TrailNote {
                    resources,
                    error: None,
                },
            )
            .await
            .map_err(|error| message(&error)),
        Err(error) => {
            attempt
                .finish(
                    &ctx.db,
                    LifecycleStatus::Failed,
                    Some(&error.to_string()),
                    TrailNote {
                        resources,
                        error: Some(crate::error::describe_loco(&error)),
                    },
                )
                .await
                .map_err(|error| message(&error))?;
            tracing::error!(lifecycle_id = %id, attempt = attempt.number, workspace_id = %workspace_id, worker_class = class.as_db_str(), error = %error, "terminal worker failure");
            Err(error)
        }
    }
}

/// Returns a running attempt to the queue to be retried after `delay`.
async fn release_for_retry(
    ctx: &AppContext,
    id: Uuid,
    attempt: i32,
    class: WorkerClass,
    workspace_id: Uuid,
    worker_name: &str,
    delay: std::time::Duration,
) -> loco_rs::Result<()> {
    let target = WorkerTarget::for_job(&ctx.db, class, workspace_id)
        .await
        .map_err(loco_rs::Error::wrap)?;
    let tag = super::registry::routing_tag(ctx, worker_name, target)?;
    let txn = crate::models::workspace_workspaces::begin_write_scope(ctx, workspace_id)
        .await
        .map_err(loco_rs::Error::wrap)?;
    Entity::release_admission_after(&txn, id, attempt, "waiting for reindex chunks", delay)
        .await
        .map_err(|error| message(&error))?;
    crate::models::queue_job_dispatch_outbox::rearm(&txn, id, tag)
        .await
        .map_err(|error| message(&error))?;
    txn.commit().await.map_err(loco_rs::Error::wrap)?;
    Ok(())
}

async fn defer_and_requeue(
    ctx: &AppContext,
    lifecycle_id: Uuid,
    attempt: Option<i32>,
    class: WorkerClass,
    workspace_id: Uuid,
    worker_name: &str,
) -> loco_rs::Result<()> {
    let target = WorkerTarget::for_job(&ctx.db, class, workspace_id)
        .await
        .map_err(loco_rs::Error::wrap)?;
    let txn = crate::models::workspace_workspaces::begin_write_scope(ctx, workspace_id)
        .await
        .map_err(loco_rs::Error::wrap)?;
    Entity::defer_for_capacity(&txn, lifecycle_id, attempt, SATURATED)
        .await
        .map_err(|error| message(&error))?;
    let tag = super::registry::routing_tag(ctx, worker_name, target)?;
    crate::models::queue_job_dispatch_outbox::rearm(&txn, lifecycle_id, tag)
        .await
        .map_err(|error| message(&error))?;
    txn.commit().await.map_err(loco_rs::Error::wrap)?;
    Ok(())
}

fn message(error: &DbErr) -> loco_rs::Error {
    loco_rs::Error::Message(error.to_string())
}
