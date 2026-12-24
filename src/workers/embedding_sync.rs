//! Generates and stores an entity's embedding vector via Loco's persistent background queue.
//!
//! A queue provider rather than a bare `tokio::spawn`: a spawned task loses every in-flight sync on a process restart, a forced kill, or a provider outage past its own retry budget, leaving the entity's `embedding` column permanently `NULL` with nothing to retry it (`tasks::resync_embeddings` is the operational recovery command for rows in that state).
//! The configured Loco queue provider persists the job, so a re-deployed or restarted process resumes it instead of losing it.
//!
//! Every job this module enqueues carries exactly one tag, the `worker-target:<name>` of the target it is for (see [`crate::workers::target`]).
//! An empty tag list makes loco's dequeue query `AND (tags IS NULL)` (confirmed against the pinned `loco-rs` 1.4.0 `bgworker/pg.rs`, and the matching logic in `sqlt.rs`/`redis.rs`), so a worker that names no target would take none of them.
//! `App::boot` therefore refuses a bare `--worker` and any tag that names no target.

use loco_rs::app::AppContext;
use loco_rs::bgworker::BackgroundWorker;
use loco_rs::prelude::async_trait;
use sea_orm::DbErr;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::YorishiroError;
use crate::models::db_enum::db_enum;
use crate::models::queue_job_lifecycles::{LifecycleStatus, TrailNote};
use crate::models::{entity_embeddings, entity_entities};

use super::lifecycle::Start;

db_enum! {
    /// The class is recorded on the job's lifecycle row and decides its priority band and concurrency limit.
    /// It does not choose the worker: that is the job's [`crate::workers::target::WorkerTarget`], which a `TenantPrivate` job derives from the tenant that owns its workspace.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WorkerClass {
        /// Runs only on compute a single tenant registered for its own workspaces.
        TenantPrivate = "tenant_private",
        /// Runs only on compute this deployment operates itself.
        Official = "official",
        /// Runs on any worker process willing to take the job; the default for a deployment with no registered compute of its own.
        Shared = "shared",
    }
}

/// Re-reading the entity and provider in `perform` preserves updates that race ahead of a queued job.
///
/// A deleted entity is not found on that re-read, and the job is a no-op.
#[derive(Clone, Serialize, Deserialize)]
pub struct EmbeddingSyncArgs {
    #[serde(default)]
    pub lifecycle_id: Option<Uuid>,
    pub workspace_id: Uuid,
    pub entity_id: Uuid,
    pub worker_class: WorkerClass,
}

impl EmbeddingSyncArgs {
    pub(crate) const JOB_NAME: &'static str = super::job_name::EMBEDDING_SYNC;
}

enum EmbeddingSyncOutcome {
    Persisted,
    Noop(&'static str),
    Superseded,
}

async fn perform_embedding_sync(
    ctx: &AppContext,
    args: &EmbeddingSyncArgs,
    failed_snapshot: &mut Option<(i64, String)>,
) -> Result<EmbeddingSyncOutcome, YorishiroError> {
    let provider =
        crate::models::workspace_workspaces::embedding_provider(ctx, args.workspace_id).await?;
    // Uses `ctx.db` (the identity pool): the worker has no tenant context, and every query scopes by `workspace_id` in its own WHERE clause.
    let record = match entity_entities::get_with_token(&ctx.db, args.workspace_id, args.entity_id)
        .await
    {
        Ok(record) => record,
        Err(DbErr::RecordNotFound(_)) => {
            tracing::debug!(entity_id = %args.entity_id, "embedding sync worker: entity no longer exists, skipping");
            return Ok(EmbeddingSyncOutcome::Noop("entity deleted after enqueue"));
        }
        Err(err) => {
            tracing::warn!(entity_id = %args.entity_id, error = %err, "embedding sync worker: failed to re-read entity");
            return Err(YorishiroError::Internal(err.into()));
        }
    };

    let mut attempt_revision = None;
    let write = match entity_embeddings::sync_embedding_for_snapshot(
        &ctx.db,
        args.workspace_id,
        &record,
        provider.as_deref(),
        &mut attempt_revision,
    )
    .await
    {
        Ok(write) => write,
        Err(YorishiroError::Conflict { .. }) => return Ok(EmbeddingSyncOutcome::Superseded),
        Err(error) => {
            *failed_snapshot =
                attempt_revision.map(|revision| (revision, record.embedding_sync_token));
            return Err(error);
        }
    };
    Ok(match write {
        entity_embeddings::EmbeddingWriteOutcome::Persisted => EmbeddingSyncOutcome::Persisted,
        entity_embeddings::EmbeddingWriteOutcome::ProviderUnavailable => {
            EmbeddingSyncOutcome::Noop(if provider.is_some() {
                "embedding provider explicitly disabled"
            } else {
                "no embedding provider configured"
            })
        }
        entity_embeddings::EmbeddingWriteOutcome::Noop => {
            EmbeddingSyncOutcome::Noop("entity has no x-embed content")
        }
    })
}

async fn perform_embedding_with_lifecycle(
    ctx: &AppContext,
    args: &EmbeddingSyncArgs,
) -> loco_rs::Result<()> {
    let _permit = crate::workers::embedding_permit(ctx).await?;
    let Some(id) = args.lifecycle_id else {
        return perform_embedding_sync(ctx, args, &mut None)
            .await
            .map(|_| ())
            .map_err(Into::into);
    };
    let (attempt, heartbeat) = match Start::claim(
        &ctx.db,
        id,
        vec![serde_json::json!({"detail": {"entity_id": args.entity_id}})],
    )
    .await
    .map_err(loco_rs::Error::wrap)?
    {
        Start::Running { attempt, heartbeat } => (attempt, heartbeat),
        Start::Skip => return Ok(()),
        Start::Saturated { .. } => {
            unreachable!("capacity is non-authoritative for embedding workers")
        }
    };
    let mut failed_snapshot = None;
    let result = perform_embedding_sync(ctx, args, &mut failed_snapshot).await;
    heartbeat.abort();
    let (status, diagnostic, error) = match result {
        Ok(EmbeddingSyncOutcome::Persisted) => (LifecycleStatus::Completed, None, None),
        Ok(EmbeddingSyncOutcome::Noop(diagnostic)) => {
            (LifecycleStatus::Completed, Some(diagnostic), None)
        }
        Ok(EmbeddingSyncOutcome::Superseded) => (
            LifecycleStatus::Cancelled,
            Some("superseded by a newer entity update"),
            None,
        ),
        Err(error) => (LifecycleStatus::Failed, None, Some(error)),
    };
    let error_diagnostic = error.as_ref().map(ToString::to_string);
    let diagnostic = diagnostic.or(error_diagnostic.as_deref());
    // The trail names the entity and the reason, so a failed sync can be followed without the queue row.
    // The generic validation text describes a request body, and a provider vector is not one.
    let note = TrailNote {
        resources: vec![serde_json::json!({"detail": {"entity_id": args.entity_id}})],
        error: error.as_ref().map(|error| match error {
            // Every validation failure here concerns the embedding the worker produced or expects, and the fixed text identifies it without repeating entity content.
            YorishiroError::ValidationFailed { .. } => (
                "validation_failed".to_owned(),
                "the embedding provider's output does not fit this workspace's configured model or dimensions"
                    .to_owned(),
            ),
            _ => (error.trail_code().to_owned(), error.trail_message()),
        }),
    };
    if let Some((revision, token)) = failed_snapshot {
        let txn = crate::db::begin_write(&ctx.db)
            .await
            .map_err(loco_rs::Error::wrap)?;
        entity_embeddings::record_failure(
            &txn,
            args.workspace_id,
            args.entity_id,
            &token,
            revision,
            error.as_ref().map_or(
                entity_embeddings::EmbeddingFailure::Unknown,
                entity_embeddings::EmbeddingFailure::classify,
            ),
        )
        .await?;
        attempt
            .finish(&txn, status, diagnostic, note)
            .await
            .map_err(loco_rs::Error::wrap)?;
        txn.commit().await.map_err(loco_rs::Error::wrap)?;
    } else {
        attempt
            .finish(&ctx.db, status, diagnostic, note)
            .await
            .map_err(loco_rs::Error::wrap)?;
    }
    error.map_or(Ok(()), |error| Err(error.into()))
}

/// It declares no tags and no queue: the durable dispatcher records a job's resolved target, and a worker process chooses which targets to serve when it starts.
pub struct EmbeddingSyncWorker {
    ctx: AppContext,
}

#[async_trait]
impl BackgroundWorker<EmbeddingSyncArgs> for EmbeddingSyncWorker {
    fn build(ctx: &AppContext) -> Self {
        Self { ctx: ctx.clone() }
    }

    async fn perform(&self, args: EmbeddingSyncArgs) -> loco_rs::Result<()> {
        perform_embedding_with_lifecycle(&self.ctx, &args).await
    }
}

pub async fn enqueue_for_class(ctx: &AppContext, args: EmbeddingSyncArgs) -> loco_rs::Result<()> {
    crate::workers::dispatch::dispatch_embedding(ctx, args)
        .await
        .map(|_| ())
}

pub(crate) async fn enqueue_after_write(
    ctx: &AppContext,
    workspace_id: Uuid,
    entity_id: Uuid,
    txn: &sea_orm::DatabaseTransaction,
) -> Result<(), YorishiroError> {
    super::dispatch::dispatch_embeddings(ctx, workspace_id, [entity_id], txn).await
}

/// Routes once for the whole batch; each entity still gets its own outbox record in `txn`.
pub(crate) async fn enqueue_many_after_write(
    ctx: &AppContext,
    workspace_id: Uuid,
    entity_ids: Vec<Uuid>,
    txn: &sea_orm::DatabaseTransaction,
) -> Result<(), YorishiroError> {
    super::dispatch::dispatch_embeddings(ctx, workspace_id, entity_ids, txn).await
}
